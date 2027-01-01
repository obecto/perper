"""The client object of a durable dataset."""

from __future__ import annotations

import asyncio
import logging
import uuid
from collections.abc import Generator, Iterable, Mapping
from datetime import datetime
from functools import partial
from types import MappingProxyType
from typing import TYPE_CHECKING, Any, ClassVar, Self

from perper import _core, _frames
from perper._core import (
    DatasetDescriptor,
    LogicalStreamId,
    LogicalStreamSpec,
    OffsetSpec,
    PublishConfig,
    Storage,
    StorageConfig,
)
from perper.backend import Backend, Request, current_backend
from perper.dataset.maintenance import MaintenanceConfig, next_merge
from perper.dataset.notices import next_version
from perper.dataset.storage import open_storage
from perper.dataset.stream import VirtualDatasetStream
from perper.dataset.versions import DatasetVersion, EditionLease, PartInfo, utc_text
from perper.dataset.worker import (
    DEFAULT_PARTITION,
    Producer,
    VirtualDatasetWorker,
    frozen,
    inspect_worker,
    resolve_params,
)
from perper.errors import (
    ConfigurationError,
    InvalidRangeError,
    MissingProducerError,
    PerperError,
    UncoveredError,
    UnsupportedOperationError,
    VersionUnavailableError,
)
from perper._frames import int_key
from perper.stream.base import apply_offsets

if TYPE_CHECKING:
    import pyarrow as pa

    from perper.live.events import Gap
    from perper.live.link import LiveBackend, LiveLink
    from perper.live.subscription import Subscription


#: What belongs to one client object, see ``_start_client``.
_CLIENT_STATE = frozenset(
    {
        "_opened",
        "_is_ready",
        "_setup_lock",
        "_requests",
        "_subscriptions",
        "_live_leases",
        "_is_closed",
    }
)


def check_keys(from_key: int, to_key: int) -> tuple[int, int]:
    """The ends of a range as integers in their order."""
    from_key, to_key = int_key(from_key), int_key(to_key)
    if from_key > to_key:
        raise InvalidRangeError(
            f"the range [{from_key}, {to_key}] is reversed: "
            "from_key must not be greater than to_key"
        )
    return from_key, to_key


class VirtualDataset:
    """The history of one source with one set of parameters.

    ``id``, the version of the code and the parameters identify the dataset, so
    every client that names the same ones shares the stored rows::

        dataset = VirtualDataset.create(
            id="measurements", worker_type=Measurements, params={"device": "A"},
            storage=StorageConfig.local("data"),
        )
        await dataset.ensure_data(0, 99)

    Creating the object opens nothing. It can be awaited, which initializes it.
    One object belongs to one event loop; clients on several loops share the work.
    A subclass is needed only for an own constructor or more operations.
    """

    #: The source, when a subclass always uses the same one.
    worker_type: ClassVar[type[VirtualDatasetWorker] | None] = None

    #: The shifts between the keys of a request and the stored ones.
    _offsets: list[OffsetSpec] = []

    @classmethod
    def create(cls, *args: Any, **kwargs: Any) -> Self:
        """Makes the client object. Takes the arguments of the constructor."""
        return cls(*args, **kwargs)

    def __init__(
        self,
        id: str,
        worker_type: type[VirtualDatasetWorker] | None = None,
        params: Mapping[str, Any] | None = None,
        storage: Storage | StorageConfig | None = None,
        publish_config: PublishConfig | None = None,
        *,
        version: str | None = None,
        namespace: str = "default",
        inputs: Mapping[str, VirtualDataset] | None = None,
        backend: Backend | None = None,
        retention: float | None = None,
    ) -> None:
        """``publish_config``, ``backend`` and ``retention`` do not belong to the
        identity. ``retention`` is how many seconds replaced files stay readable,
        a week without it.

        ``inputs`` are the datasets the source computes from, by role. Perper
        fills and pins the needed range of each before a part starts, and the
        worker finds them in ``self.context.inputs``.
        """
        worker_type = worker_type or type(self).worker_type
        if worker_type is None:
            raise ConfigurationError(f"the dataset '{id}' needs a worker_type")
        traits = inspect_worker(worker_type)
        resolved = resolve_params(worker_type.params_schema, worker_type.defaults, params)
        view = frozen(resolved)
        inputs = dict(inputs or {})
        split = worker_type.split_range
        schema = worker_type.schema
        producer = Producer(
            split=partial(split, params=view) if traits.split_takes_params else split,
            create_worker=partial(worker_type, id, view),
            traits=traits,
            schema=None if schema is None else _frames.normalize_schema(schema),
            inputs=inputs,
            input_ranges=partial(worker_type.input_ranges, params=view),
            live_shards=partial(worker_type.live_shards, view),
            identity=tuple(worker_type.identity),
        )
        self._define(
            producer,
            id=id,
            version=resolve_version(id, worker_type.version, version),
            schema_version=worker_type.schema_version,
            params=resolved,
            private=worker_type.private_params,
            namespace=namespace,
            storage=storage,
            publish_config=publish_config,
            backend=backend,
            retention=retention,
        )

    def _define(
        self,
        producer: Producer,
        *,
        id: str,
        version: str,
        schema_version: str,
        params: dict[str, Any],
        private: Any,
        namespace: str,
        storage: Storage | StorageConfig | None,
        publish_config: PublishConfig | None,
        backend: Backend | None,
        retention: float | None,
    ) -> None:
        self._producer: Producer | None = producer
        self._spec: LogicalStreamSpec | None = LogicalStreamSpec(
            namespace,
            id,
            version,
            schema_version,
            params,
            None,
            {role: dataset.stream_id for role, dataset in producer.inputs.items()},
        )
        self._private = set(private)
        self._describe(
            id=id,
            version=version,
            schema_version=schema_version,
            namespace=namespace,
            params={k: v for k, v in params.items() if k not in self._private},
            stream_id=self._spec.logical_stream_id(),
        )
        self._publish_config = publish_config
        self._storage_choice = storage
        self._descriptor: DatasetDescriptor | None = None
        self._backend = backend
        self.retention = retention
        self._start_client()

    def _describe(self, **facts: Any) -> None:
        self.id: str = facts["id"]
        self.version: str = facts["version"]
        self.schema_version: str = facts["schema_version"]
        self.namespace: str = facts["namespace"]
        self._params: dict[str, Any] = facts["params"]
        self.stream_id: LogicalStreamId = facts["stream_id"]

    def _start_client(self) -> None:
        self._opened: Storage | None = None
        self._is_ready = False
        self._setup_lock = asyncio.Lock()
        self._requests: set[Request] = set()
        self._subscriptions: set[Subscription] = set()
        self._live_leases: dict[str, list[LiveLink]] = {}
        self._is_closed = False

    def __getstate__(self) -> dict[str, Any]:
        """What another process needs to be a client of the same dataset. It
        opens the storage itself and uses its own backend."""
        state = {name: self.__dict__[name] for name in self.__dict__ if name not in _CLIENT_STATE}
        return {**state, "_storage_choice": self.storage.config, "_backend": None}

    def __setstate__(self, state: dict[str, Any]) -> None:
        self.__dict__.update(state)
        self._start_client()

    @classmethod
    def _from_descriptor(cls, storage: Storage, found: DatasetDescriptor) -> Self:
        """The client of a published dataset without the code that fills it."""
        dataset = cls.__new__(cls)
        dataset._producer = None
        dataset._spec = None
        dataset._private = set()
        dataset._describe(
            id=found.name,
            version=found.code_version,
            schema_version=found.schema_version,
            namespace=found.namespace,
            params=found.params,
            stream_id=found.stream,
        )
        dataset._publish_config = None
        dataset._storage_choice = storage
        dataset._descriptor = found
        dataset._backend = None
        dataset.retention = None
        dataset._start_client()
        return dataset

    # What it is

    @property
    def name(self) -> str:
        """The name of the definition, the same as ``id``."""
        return self.id

    @property
    def params(self) -> Mapping[str, Any]:
        """The full parameters, without the private ones."""
        return MappingProxyType(self._params)

    @property
    def schema(self) -> pa.Schema | None:
        """The columns, or ``None`` while they are not known here."""
        if self._producer is not None and self._producer.schema is not None:
            return self._producer.schema
        return None if self._descriptor is None else self._descriptor.schema

    @property
    def publish_config(self) -> PublishConfig:
        """When results are published. Does not belong to the identity."""
        return self._publish_config or PublishConfig()

    @property
    def can_produce(self) -> bool:
        """Whether this process has the code that fills missing history."""
        return self._producer is not None and self._producer.traits.has_history

    def __repr__(self) -> str:
        return (
            f"<{type(self).__name__} {self.id!r} version={self.version!r} params={self._params!r}>"
        )

    # Life cycle

    @property
    def storage(self) -> Storage:
        """The storage, opened on first use."""
        if self._opened is None:
            self._opened = open_storage(self._storage_choice)
        return self._opened

    @property
    def artifacts(self) -> _core.Artifacts:
        """The large results of this dataset, such as the weights of a model. Its
        records name them, and ``read`` fails if the bytes are not those named."""
        return _core.Artifacts(self.storage, self.stream_id)

    async def initialize(self) -> Self:
        """Prepares the client. Repeated and concurrent calls prepare it once.

        Reading and filling call this by themselves.
        """
        if not self._is_ready:
            async with self._setup_lock:
                if not self._is_ready:
                    await self._setup()
                    self._is_ready = True
        return self

    async def _setup(self) -> None:
        """What a subclass has to do once before the first use."""
        _ = self.storage

    def __await__(self) -> Generator[Any, None, Self]:
        return self.initialize().__await__()

    async def close(self) -> None:
        """Gives up the requests of this client. Whoever waits for one of them
        gets an error. Other clients, the shared work they need and the stored
        rows are not affected."""
        self._is_closed = True
        requests = list(self._requests)
        self._requests.clear()
        subscriptions = list(self._subscriptions)
        await asyncio.gather(
            *(request.close() for request in requests),
            *(subscription.close() for subscription in subscriptions),
            *(self.stop_live(lease) for lease in list(self._live_leases)),
        )

    async def __aenter__(self) -> Self:
        return await self.initialize()

    async def __aexit__(self, *_: object) -> None:
        await self.close()

    # History

    def _stored_range(self, from_key: int, to_key: int) -> tuple[int, int] | None:
        """The stored keys that answer a request, or ``None`` for no keys."""
        return apply_offsets(self._offsets, from_key, to_key)

    def _history(self, *, pins: bool = True) -> _core.History:
        if self._descriptor is not None:
            return _core.History.from_descriptor(self.storage, self._descriptor, pins=pins)
        return _core.History(self.storage, self.stream_id, pins=pins)

    async def _snapshot(
        self, version: int | None = None, *, pins: bool = True
    ) -> _core.Snapshot | None:
        """A published version. Only one whose files are read needs a pin,
        which is written to the storage.

        The log and the local cache can still have a fixed version whose files
        were cleaned up. Without a pin the store is asked at every call, so that
        every way to look at such a version gives the same answer."""
        snapshot = await self._load(version, pins=pins)
        if snapshot is not None and self._descriptor is None:
            self._descriptor = snapshot.descriptor
        return snapshot

    async def _load(
        self, version: int | None = None, *, pins: bool = True
    ) -> _core.Snapshot | None:
        """Loads a version, and tells which tables were found to be very large."""
        snapshot = await self._history(pins=pins).snapshot(version)
        for stream, files, size in _core.take_large_tables():
            logging.getLogger("perper.dataset").warning(
                "table %s has %d files, and its log takes about %d MiB in memory: more than all "
                "other tables may take together. Only one such table is remembered at a time. "
                "If many of the files are small, whoever writes the table can join them in its "
                "maintenance",
                stream,
                files,
                size >> 20,
            )
        return snapshot

    def _partitions(self, snapshot: _core.Snapshot) -> list[str]:
        """The partitions that all have to be covered."""
        if self.can_produce:
            return [DEFAULT_PARTITION]
        return snapshot.partitions or [DEFAULT_PARTITION]

    def _gaps_of(
        self,
        snapshot: _core.Snapshot | None,
        from_key: int,
        to_key: int,
        input_versions: Mapping[str, int] | None = None,
    ) -> list[tuple[int, int]]:
        if snapshot is None:
            return [(from_key, to_key)]
        gaps = snapshot.find_gaps(
            from_key, to_key, self._partitions(snapshot), input_versions=input_versions
        )
        return [gap.as_closed() for gap in gaps]

    async def find_gaps(
        self,
        from_key: int,
        to_key: int,
        *,
        version: int | None = None,
        input_versions: Mapping[str, int] | None = None,
    ) -> list[tuple[int, int]]:
        """The ranges of ``[from_key, to_key]`` that are not covered.

        Only looks: it writes nothing, reserves nothing, starts no work and does
        not touch the source. ``version`` asks about a fixed version, which has
        to be readable.

        ``input_versions`` has the versions of the inputs by role. What was
        computed from another version of one of them is missing, also when that
        one is newer. So are keys with late rows from another version, or from
        an unknown one. Roles that are not named are not checked.

        Without ``version`` and ``input_versions`` this is what :meth:`ensure_data`
        would fill and what a reader would wait for. With one of them the answer
        can have more: :meth:`ensure_data` adds nothing to a fixed version, and
        does not compute again what came from another version of an input. A
        reader with the same arguments does not wait, it raises
        :class:`~perper.errors.UncoveredError`.

        The keys of a declared gap count as covered, although records in them may
        be lost, so they are not here: see :meth:`find_incomplete`.
        """
        wanted = self._stored_range(*check_keys(from_key, to_key))
        if wanted is None:
            return []
        await self.initialize()
        snapshot = await self._snapshot(version, pins=False)
        return self._gaps_of(snapshot, *wanted, self._checked_roles(input_versions))

    async def find_incomplete(
        self,
        from_key: int,
        to_key: int,
        *,
        version: int | None = None,
        input_versions: Mapping[str, int] | None = None,
    ) -> list[tuple[int, int]]:
        """The ranges of ``[from_key, to_key]`` in which records may be missing:
        what :meth:`find_gaps` returns for the same arguments, and the declared
        gaps of the same version. Outside of them this version knows of no loss.
        That does not prove that every record is stored: a late one may still
        await its publication. A gap of an input is not in the answer of a dataset
        that is computed from it: ask the input too.

        As in :meth:`find_gaps`, the answer of a dataset that was made from a
        stream with an ``offset`` is about the shifted range. So it can reach
        beyond the question: after ``offset(-2, 3)``, with nothing published, 10
        to 19 gives ``[(8, 22)]``.

        Not for a loop that fills what it finds: :meth:`ensure_data` does not ask
        the source for a declared gap again, and only :meth:`fill_gap` ends one.
        A gap counts also if it is one of only some symbols, which
        :meth:`declared_gaps` names. Only looks, like :meth:`find_gaps`.
        """
        from perper.live.events import gaps_among

        wanted = self._stored_range(*check_keys(from_key, to_key))
        if wanted is None:
            return []
        await self.initialize()
        snapshot = await self._snapshot(version, pins=False)
        found = self._gaps_of(snapshot, *wanted, self._checked_roles(input_versions))
        if snapshot is not None:
            first, last = wanted
            partitions = self._partitions(snapshot)
            found += [
                (max(gap.from_key, first), min(gap.to_key, last))
                for gap in gaps_among(snapshot.facts).values()
                if gap.partition in partitions and gap.from_key <= last and gap.to_key >= first
            ]
        joined: list[tuple[int, int]] = []
        for low, high in sorted(found):
            if joined and low <= joined[-1][1] + 1:
                joined[-1] = joined[-1][0], max(high, joined[-1][1])
            else:
                joined.append((low, high))
        return joined

    def _checked_roles(self, input_versions: Mapping[str, int] | None) -> dict[str, int] | None:
        """The versions by role, if the dataset has all these inputs. A wrong
        name would only look like missing keys."""
        if not input_versions:
            return None
        if self._producer is not None:
            known = set(self._producer.inputs)
        else:
            known = set(self._descriptor.inputs)
        unknown = sorted(set(input_versions) - known)
        if unknown:
            raise ConfigurationError(
                f"the dataset '{self.id}' has no inputs {unknown}, only {sorted(known)}"
            )
        return dict(input_versions)

    # Published versions

    def _version_of(self, snapshot: _core.Snapshot) -> DatasetVersion:
        return DatasetVersion(
            stream_id=str(snapshot.stream),
            table_id=snapshot.table_id,
            generation=snapshot.generation,
            table_version=snapshot.version,
            code_version=self.version,
            schema_version=self.schema_version,
        )

    async def latest_version(self) -> DatasetVersion | None:
        """The newest version, or ``None`` before the first publication. Only
        looks and writes nothing."""
        await self.initialize()
        snapshot = await self._snapshot(pins=False)
        # A table without a description belongs to a publisher that has not
        # published anything yet.
        if snapshot is None or snapshot.descriptor is None:
            return None
        return self._version_of(snapshot)

    async def describe_version(self, table_version: int) -> DatasetVersion:
        """A version that can be read now. Only looks and writes nothing.

        Raises :class:`~perper.errors.VersionUnavailableError` when it was never
        published or some of its files are gone. To keep it readable, see
        :meth:`protect_edition`.
        """
        await self.initialize()
        return self._version_of(await self._published(table_version))

    async def _published(self, table_version: int) -> _core.Snapshot:
        """A fixed version with published rows or proofs, without a pin."""
        snapshot = await self._snapshot(table_version, pins=False)
        if snapshot is None or snapshot.descriptor is None:
            raise VersionUnavailableError(
                f"version {table_version} of the dataset '{self.id}' has nothing published"
            )
        return snapshot

    async def parts(self, from_key: int, to_key: int, *, version: int) -> list[PartInfo]:
        """The published parts of a version with a key in ``[from_key, to_key]``,
        by partition and key. Each is given whole, also beyond the range.

        They tell from which versions of the inputs the rows were computed, and
        their digests prove the rows. Late rows that joined them afterwards are
        not included, but :meth:`find_gaps` takes them into account. Only looks
        and writes nothing. Raises
        :class:`~perper.errors.VersionUnavailableError` like
        :meth:`describe_version`.
        """
        wanted = self._stored_range(*check_keys(from_key, to_key))
        await self.initialize()
        snapshot = await self._published(version)
        if wanted is None:
            return []
        parts = [PartInfo._of(part) for part in snapshot.parts(*wanted)]
        return sorted(parts, key=lambda part: (part.partition, part.interval))

    async def corrected_between(
        self, from_key: int, to_key: int, *, versions: tuple[int, int]
    ) -> list[tuple[int, int]]:
        """The keys of ``[from_key, to_key]`` whose published rows were
        corrected between two versions, in the order of the corrections.

        More keys, or the same rows in other files, are not a correction. The
        files of the two versions need not be there any more. Only looks and
        writes nothing.
        """
        wanted = self._stored_range(*check_keys(from_key, to_key))
        await self.initialize()
        earlier, later = min(versions), max(versions)
        snapshot = await self._snapshot(pins=False)
        if snapshot is None or snapshot.version < later:
            raise VersionUnavailableError(
                f"the dataset '{self.id}' has no version {later} yet"
            )
        if wanted is None:
            return []
        return [
            (max(low, wanted[0]), min(high, wanted[1]))
            for record in snapshot.revisions_since(earlier)
            if record.version <= later
            for low, high in (each.as_closed() for each in record.affected)
            if low <= wanted[1] and high >= wanted[0]
        ]

    async def protect_edition(
        self,
        edition_id: str,
        table_version: int,
        *,
        owner: str,
        manifest_sha256: str,
        until_utc: datetime | None = None,
    ) -> EditionLease:
        """Keeps a version readable for a published edition, whoever cleans up.

        The protection is stored beside the table, so it outlives this process
        and needs no renewal. It ends with :meth:`release_edition` or after
        ``until_utc`` by the clock of the storage. When this returns, every file
        of the version is there. Raises
        :class:`~perper.errors.VersionUnavailableError` like
        :meth:`describe_version`.

        Repeating a call changes nothing. Other terms for the same edition are
        refused: release it first, or protect the version under another name.
        Of calls with different terms at the same time at most one succeeds, and
        all of them may be refused.
        """
        self._check_open()
        until = utc_text("until_utc", until_utc)
        await self.initialize()
        lease = await self._history(pins=False).protect_edition(
            edition_id, table_version, owner, manifest_sha256, until
        )
        return EditionLease._of(lease)

    async def release_edition(self, edition_id: str) -> bool:
        """Ends the protection by an edition, and stops calls that are about to
        protect it. Returns whether the edition existed."""
        self._check_open()
        await self.initialize()
        return await self._history(pins=False).release_edition(edition_id)

    async def list_editions(self) -> list[EditionLease]:
        """The editions that were not released, by name. One that is past its
        ``until_utc`` protects nothing, but stays in the list."""
        await self.initialize()
        found = await self._history(pins=False).editions()
        return [EditionLease._of(lease) for lease in found]

    async def ensure_data(self, from_key: int, to_key: int) -> None:
        """Returns when the whole range is covered, including the parts that are
        proven to have no rows. Declared gaps count as covered: see
        :meth:`find_incomplete`."""
        wanted = self._stored_range(*check_keys(from_key, to_key))
        if wanted is None:
            return
        await self.initialize()
        gaps = self._gaps_of(await self._snapshot(pins=False), *wanted)
        if not gaps:
            return
        request = await self._open_request(gaps[0], *wanted)
        try:
            await request.wait()
        finally:
            await self._release(request)

    async def _open_request(self, gap: tuple[int, int], from_key: int, to_key: int) -> Request:
        self._check_open()
        if self._producer is None:
            raise MissingProducerError(
                f"the dataset '{self.id}' version {self.version} has no published rows "
                f"or proof for {list(gap)}, and this process has no code to fill it: "
                "register its worker type under this name, version and parameters"
            )
        if not self._producer.traits.has_history:
            raise UnsupportedOperationError(
                f"the source of the dataset '{self.id}' has no history, so {list(gap)} "
                "cannot be filled"
            )
        backend = self._backend or current_backend()
        request = await backend.open_request(self, from_key, to_key)
        self._requests.add(request)
        if self._is_closed:
            # Closed while the request was on its way.
            await self._release(request)
        self._check_open()
        return request

    def _check_open(self) -> None:
        if self._is_closed:
            raise PerperError(f"the client of the dataset '{self.id}' is closed")

    async def _release(self, request: Request) -> None:
        self._requests.discard(request)
        await request.close()

    def _uncovered(
        self,
        gap: tuple[int, int],
        version: int | None,
        input_versions: Mapping[str, int] | None = None,
    ) -> UncoveredError:
        if version is None:
            return UncoveredError(f"the dataset '{self.id}' has nothing published yet")
        source = f" with rows computed from {input_versions}" if input_versions else ""
        return UncoveredError(
            f"version {version} of the dataset '{self.id}' does not cover {list(gap)}{source}"
        )

    # Live input

    def _live_backend(self) -> LiveBackend | None:
        """The backend, if it keeps the live records of this dataset."""
        if self._producer is None or not self._producer.traits.has_live:
            return None
        backend = self._backend or current_backend()
        return backend if getattr(backend, "live", None) is not None else None

    async def subscribe(
        self,
        from_key: int | None = None,
        *,
        partitions: Iterable[str] | None = None,
        ordered: bool = False,
        replay: bool = True,
        poll_interval: float | None = None,
    ) -> Subscription:
        """Follows the dataset. Returns once the subscriber is registered.

        The subscription is an asynchronous iterator over the events of
        :mod:`perper.live`: records, declared gaps, late changes, watermarks.
        It begins with the stored records from ``from_key`` on, or, without a
        key, with the next live record.

        Live records are given at once, also while another shard of their
        partition stands still. With ``ordered`` they wait until no earlier key
        can follow. A subscriber that is slower than the buffer continues from
        the storage; without ``replay`` it gets an error instead.

        With ``poll_interval`` it needs no live source here and looks for new
        versions of the table every so many seconds.
        """
        from perper.live.subscription import check_live, open_subscription

        self._check_open()
        await self.initialize()
        backend = None
        if poll_interval is None:
            backend = check_live(self, self._backend or current_backend())
        elif poll_interval <= 0:
            raise ConfigurationError("poll_interval must be positive")
        return await open_subscription(
            self,
            backend,
            None if from_key is None else int_key(from_key),
            partitions=partitions,
            ordered=ordered,
            replay=replay,
            poll_interval=poll_interval,
        )

    async def unsubscribe(self, subscription: Subscription) -> None:
        """Ends a subscription, the same as its ``close``."""
        await subscription.close()

    async def start_live(self) -> str:
        """Keeps the live source running without a reader. Returns the lease,
        which lasts for the ``lease_timeout`` of the backend after the last
        :meth:`heartbeat`."""
        from perper.live.subscription import check_live

        self._check_open()
        await self.initialize()
        backend = check_live(self, self._backend or current_backend())
        lease = uuid.uuid4().hex
        self._live_leases[lease] = await backend.open_live(self, lease)
        return lease

    async def heartbeat(self, lease: str) -> None:
        """Renews a lease of :meth:`start_live`. Starts the source again if it
        is gone."""
        from perper.live.link import LinkLost

        if lease not in self._live_leases:
            raise PerperError(f"the lease {lease} is not one of this client")
        try:
            for link in self._live_leases[lease]:
                await link.keep(lease)
        except LinkLost:
            backend = self._backend or current_backend()
            self._live_leases[lease] = await backend.open_live(self, lease)

    async def stop_live(self, lease: str) -> None:
        """Gives a lease back. The source stops after the last one."""
        from perper.live.link import LinkLost

        for link in self._live_leases.pop(lease, []):
            try:
                await link.release(lease)
            except LinkLost:
                pass  # Its leases are gone too.

    async def declared_gaps(self) -> list[Gap]:
        """The published stretches in which live records may be missing. For a
        range together with what is not covered, see :meth:`find_incomplete`."""
        from perper.live.events import gaps_among

        await self.initialize()
        snapshot = await self._snapshot(pins=False)
        return [] if snapshot is None else list(gaps_among(snapshot.facts).values())

    async def fill_gap(self, gap: Gap, item: Any) -> int:
        """Publishes the records of a declared gap, which ends it, as one
        revision. Returns the version. Subscribers that have passed the keys
        hear of it. Of a longer gap the rest stays declared, and gaps with another
        reason stay as they are. This can be repeated, also with other keys: the
        records that were given for the same loss are left out. A gap that was
        declared later with the same keys is another loss with its own records,
        which are added even if they look like earlier ones. Only the identity of
        a producer, if it has one, says that two records are the same: such ones
        are added once, and it is an error if their contents differ. Every record
        must have a key of the gap. After an error nothing has changed."""
        self._check_open()
        if self._producer is None:
            raise MissingProducerError(f"this process has no code for the dataset '{self.id}'")
        await self.initialize()
        backend = self._backend or current_backend()
        if isinstance(item, list):
            item = _frames.rows_to_frame(item)
        return await backend.add_late(self, gap.partition, item, gap.name, {}, gap)

    # Maintenance and observation

    async def maintain(self, config: MaintenanceConfig | None = None) -> dict[str, Any] | None:
        """Merges small files and removes those nobody needs any more, once.
        Returns what was done, or ``None`` when nothing is published yet.

        :class:`perper.dataset.MaintenanceRunner` does this in the background.
        """
        self._check_open()
        if self._producer is None:
            raise MissingProducerError(f"this process has no code for the dataset '{self.id}'")
        await self.initialize()
        if await self._snapshot(pins=False) is None:
            return None
        backend = self._backend or current_backend()
        return await backend.maintain(self, config or MaintenanceConfig())

    async def wait_published(self, seen: Any = None) -> Any:
        """Returns when more is published than what is ``seen``: the result of
        the last call, or ``None`` for the first one. In a local storage it
        notices the publications of all processes, in a store of objects those
        that go through the backend. Starts nothing."""
        self._check_open()
        await self.initialize()
        backend = self._backend or current_backend()
        told = partial(backend.wait_published, self)
        return await next_version(self.storage, self.stream_id, seen, told)

    async def next_merge(self, config: MaintenanceConfig) -> float | None:
        """When :meth:`maintain` has files to merge, as seconds since the epoch,
        or ``None`` while there are none. Reads the log of the table only."""
        self._check_open()
        await self.initialize()
        snapshot = await self._snapshot(pins=False)
        return None if snapshot is None else next_merge(snapshot, self.publish_config, config)

    async def status(self) -> dict[str, Any]:
        """What happens with this dataset now and what was measured. Starts
        nothing. All times are in seconds.

        ``requests``, ``reservations``, ``parts``, ``live`` and ``maintenance``
        show the work, and what each part waits for. ``writing`` has the memory
        of all writers, the highest memory of one, and the closed files that
        wait for their upload. A part shows its own ``writer``.

        ``submissions`` are the last ones: their reasons and proven ranges, the
        target, the last estimate and the actual size of every file, and the
        waiting for a proof, for the size or the time, for the upload, for the
        right to publish and for the publication. ``last_transaction`` has the
        files and the size of one version. ``counters`` sum all this up since
        the backend exists. Their input is everything that the sources gave, also
        the records of live sources that found no room or were late. ``live`` has
        the ``rows`` and ``bytes`` of the running capture alone.
        """
        await self.initialize()
        found = await (self._backend or current_backend()).status(self)
        return {**found, "pinned_versions": await self._history(pins=False).active_pins()}

    def to_stream(
        self,
        *,
        version: int | None = None,
        pin: bool = True,
        input_versions: Mapping[str, int] | None = None,
    ) -> VirtualDatasetStream:
        """A stream over the stored rows.

        Reading fills what is missing and gives each published part at once.
        With ``version`` it reads one fixed version and fills nothing.

        A read protects its version from being cleaned up, for which it writes
        to the storage. With ``pin=False`` it only reads: it writes nothing and
        starts no work, so missing keys raise
        :class:`~perper.errors.UncoveredError` and live records are refused. A
        fixed version whose files are gone, or a file that is removed before it
        is read, raises :class:`~perper.errors.VersionUnavailableError`.

        With ``input_versions`` only rows that were computed from these versions
        of the inputs are given, see :meth:`find_gaps`. For other keys it raises
        :class:`~perper.errors.UncoveredError` and fills nothing, because the
        source computes from the latest versions.
        """
        return VirtualDatasetStream(self, version, pin=pin, input_versions=input_versions)


def resolve_version(name: str, declared: str | None, chosen: str | None) -> str:
    """The version of a definition, given by the code or by its user."""
    for version in (declared, chosen):
        if version is not None and not isinstance(version, str):
            raise ConfigurationError(f"the version of '{name}' must be a string")
    if declared is not None and chosen is not None and declared != chosen:
        raise ConfigurationError(
            f"'{name}' was asked for in version {chosen}, but the code has the version {declared}"
        )
    return chosen or declared or "1"
