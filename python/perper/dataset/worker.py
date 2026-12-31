"""What the author of a source writes, and what a worker is told."""

from __future__ import annotations

import asyncio
import inspect
import weakref
from collections.abc import AsyncIterable, Callable, Mapping, Sequence
from dataclasses import dataclass, field
from types import MappingProxyType
from typing import TYPE_CHECKING, Any, ClassVar

from perper._core import (
    ArtifactRef,
    Artifacts,
    Quantity,
    StartState,
    default_split_range,
    normalize_params,
)
from perper.errors import (
    ConfigurationError,
    InvalidInputError,
    UnsupportedOperationError,
)
from perper._frames import int_key

if TYPE_CHECKING:
    import pyarrow as pa

    from perper.dataset.base import VirtualDataset
    from perper.dataset.stream import VirtualDatasetStream

#: The logical partition of a dataset that is not divided into partitions.
DEFAULT_PARTITION = "default"


class WorkerContext:
    """What applies to one assignment of a worker."""

    def __init__(
        self,
        *,
        from_key: int | None,
        to_key: int | None,
        partition: str = DEFAULT_PARTITION,
        inputs: Mapping[str, VirtualDatasetStream] | None = None,
        start: StartState | None = None,
        cancellation_event: asyncio.Event | None = None,
        prove: Callable[..., None] | None = None,
        artifacts: Artifacts | None = None,
        dataset: VirtualDataset | None = None,
    ) -> None:
        #: The logical partition.
        self.partition = partition
        #: The pinned inputs by role, as streams of one fixed version.
        self.inputs = MappingProxyType(dict(inputs or {}))
        #: The state the part starts from. ``None`` for live input.
        self.start = start
        #: Set when nobody needs the work any more.
        self.cancellation_event = cancellation_event or asyncio.Event()
        #: Keeps the large results of this dataset, such as the weights of a model.
        #: Give what ``put`` returns to ``report_progress``. ``None`` for live input.
        self.artifacts = artifacts
        #: The dataset that the part belongs to, for a source that goes on from
        #: what is already published. Read a fixed version of it: a missing key
        #: of the newest one would wait for this part. ``None`` for live input.
        self.dataset = dataset
        self._from_key = from_key
        self._to_key = to_key
        # Takes the last complete key and the position of the source. Only a
        # context with ``artifacts`` gives it a third argument, and only for a
        # proof that has some: their references.
        self._prove = prove
        # The first key that is not reported as complete, and the first one that
        # is neither that nor among the given rows.
        self._unproven = from_key
        self._unseen = from_key

    def _saw_row(self, key: int) -> None:
        if self._unseen is None or key >= self._unseen:
            self._unseen = key + 1

    def report_progress(
        self,
        through_key: int,
        *,
        source_position: str | None = None,
        artifacts: Sequence[ArtifactRef] = (),
    ) -> None:
        """States that every record up to and including ``through_key`` was
        given, whether there were any or not.

        Without it a key counts as complete when a later one follows or the
        retrieval ends. ``source_position`` is kept with the published result.

        ``artifacts`` are those of the records that this call completes. They
        are published in one commit with the records, and not at all if one of
        them is not stored whole.
        """
        artifacts = tuple(artifacts)
        if artifacts and self.artifacts is None:
            raise UnsupportedOperationError("live records cannot have artifacts")
        through_key = int_key(through_key)
        if self._to_key is not None:
            through_key = min(through_key, self._to_key)
        if self._unproven is not None and through_key < self._unproven:
            if artifacts:
                raise InvalidInputError(
                    f"the keys through {through_key} are already complete, so nothing "
                    "would be published with these artifacts"
                )
            return
        self._unproven = through_key + 1
        self._saw_row(through_key)
        if self._prove is None:
            return
        if artifacts:
            self._prove(through_key, source_position, artifacts)
        else:
            self._prove(through_key, source_position)

    def report_empty_range(
        self, from_key: int, to_key: int, *, source_position: str | None = None
    ) -> None:
        """States that the source has no record in ``[from_key, to_key]``.

        The range has to follow what is already given or proven. Otherwise the
        keys in between would count as complete without a proof.
        """
        from_key, to_key = int_key(from_key), int_key(to_key)
        if from_key > to_key:
            raise InvalidInputError(f"the empty range [{from_key}, {to_key}] is reversed")
        if self._unseen is not None and from_key > self._unseen:
            raise InvalidInputError(
                f"[{from_key}, {to_key}] is reported as empty, but nothing is known "
                f"about the keys from {self._unseen}"
            )
        self.report_progress(to_key, source_position=source_position)


@dataclass(frozen=True)
class LiveShard:
    """One connection of a live source and what it carries."""

    #: The partitions its records belong to. Several shards may share one.
    partitions: tuple[str, ...] = (DEFAULT_PARTITION,)
    #: What is missing when this connection loses records, for the readers.
    symbols: tuple[str, ...] = ()

    def __post_init__(self) -> None:
        for name in ("partitions", "symbols"):
            value = getattr(self, name)
            if isinstance(value, str):
                raise ConfigurationError(f"{name} must be a sequence of names, not {value!r}")
            object.__setattr__(self, name, tuple(value))
        if not self.partitions:
            raise ConfigurationError("a live shard needs a partition")


@dataclass(frozen=True)
class LiveRows:
    """Live records of a partition other than the first one of the shard."""

    partition: str
    #: A pair ``(key, value)``, a data frame or Arrow data.
    rows: Any


class VirtualDatasetWorker:
    """A source of a dataset. The only class an author has to write.

    Override ``_retrieve_range`` for history, ``_retrieve_live`` for live input,
    or both. Perper creates as many instances as there is independent work and
    gives each its own resources.
    """

    #: The version of the code. Change it when the results change.
    version: ClassVar[str | None] = None
    #: The version of the meaning of the columns.
    schema_version: ClassVar[str] = "1"
    #: The columns, as a ``pyarrow.Schema``. The column ``key`` may be left out.
    #: Without a schema it is taken from the first rows.
    schema: ClassVar[pa.Schema | None] = None
    #: The type of each parameter: ``int``, ``float``, ``str``, ``bool``,
    #: ``bytes``, ``list``, ``dict`` or :class:`perper.Quantity`, or its name.
    params_schema: ClassVar[Mapping[str, Any] | None] = None
    #: The parameters that may be left out, with their values.
    defaults: ClassVar[Mapping[str, Any]] = {}
    #: Parameters that identify the dataset but are not shown in the catalog.
    private_params: ClassVar[Sequence[str]] = ()
    #: The columns, besides the key, that tell two records with the same key
    #: apart, such as a sequence number. Without them the whole record counts.
    identity: ClassVar[Sequence[str]] = ()
    #: Whether a part goes on from what the parts before it have published. Then
    #: one part runs at a time, the lowest keys first, and the next one begins
    #: after its commit.
    is_sequential: ClassVar[bool] = False

    #: What applies to the current assignment.
    context: WorkerContext

    def __init__(self, dataset_id: str, params: Mapping[str, Any]) -> None:
        self.dataset_id = dataset_id
        self.params = params

    async def _initialize(self) -> None:
        """Opens the resources of this instance. Called once, before any work."""

    def _retrieve_range(self, from_key: int, to_key: int) -> AsyncIterable[Any]:
        """Yields the records of ``[from_key, to_key]`` in the order of the keys.

        Each item is a pair ``(key, value)``, a data frame with the column
        ``key``, or an Arrow record batch or table. The end of the iteration
        states that the range is complete.
        """
        raise UnsupportedOperationError(f"{type(self).__name__} has no history")

    def _retrieve_live(self, cancellation_event: asyncio.Event) -> AsyncIterable[Any]:
        """Yields new records until the event is set.

        Each item is one of those of ``_retrieve_range``, or :class:`LiveRows`.
        A key is complete when a higher one follows. A source whose records come
        in the order of their arrival takes the keys from
        ``self.context.receive_key()`` instead. A dataset that keeps its live
        records calls this once per shard, see ``live_shards``.
        """
        raise UnsupportedOperationError(f"{type(self).__name__} has no live input")

    async def _close(self) -> None:
        """Releases the resources of this instance."""

    @classmethod
    def split_range(cls, from_key: int, to_key: int) -> list[tuple[int, int]]:
        """How a missing range is divided into independent parts.

        The parts include their ends, are ordered and leave no key out. Add
        ``*, params`` to the arguments to get the parameters of the dataset.
        The result may depend on nothing else.
        """
        return default_split_range(from_key, to_key)

    @classmethod
    def live_shards(cls, params: Mapping[str, Any]) -> Mapping[str, LiveShard]:
        """The connections of the live source by name. Each has an instance of
        its own, which finds its name in ``self.context.shard``."""
        return {"default": LiveShard()}

    @classmethod
    def input_ranges(
        cls, from_key: int, to_key: int, params: Mapping[str, Any]
    ) -> dict[str, tuple[int, int]]:
        """The keys needed of each input for an output range. An input that is
        not named is needed in the same range."""
        return {}


@dataclass(frozen=True)
class WorkerTraits:
    """What the definition of a worker says without an instance."""

    split_takes_params: bool
    has_history: bool
    has_live: bool
    is_sequential: bool = False


_traits: weakref.WeakKeyDictionary[type, WorkerTraits] = weakref.WeakKeyDictionary()


def inspect_worker(worker_type: Any) -> WorkerTraits:
    """Checks a worker type. The arguments of its methods are read only once."""
    if not (isinstance(worker_type, type) and issubclass(worker_type, VirtualDatasetWorker)):
        raise ConfigurationError(
            f"worker_type must be a subclass of VirtualDatasetWorker, not {worker_type!r}"
        )
    if worker_type not in _traits:
        _traits[worker_type] = WorkerTraits(
            split_takes_params=_split_takes_params(worker_type),
            has_history=_overrides(worker_type, "_retrieve_range"),
            has_live=_overrides(worker_type, "_retrieve_live"),
            is_sequential=worker_type.is_sequential,
        )
    return _traits[worker_type]


def _overrides(worker_type: type, name: str) -> bool:
    return getattr(worker_type, name) is not getattr(VirtualDatasetWorker, name)


def _split_takes_params(worker_type: type) -> bool:
    where = f"{worker_type.__qualname__}.split_range"
    declared = inspect.getattr_static(worker_type, "split_range")
    if not isinstance(declared, classmethod):
        raise ConfigurationError(f"{where} must be a classmethod")
    method = worker_type.split_range
    if inspect.iscoroutinefunction(method) or inspect.isasyncgenfunction(method):
        raise ConfigurationError(f"{where} must not be asynchronous")
    signature = inspect.signature(method)
    takes_params = "params" in signature.parameters
    try:
        signature.bind(0, 0, **({"params": {}} if takes_params else {}))
    except TypeError as error:
        raise ConfigurationError(
            f"{where} must take (cls, from_key, to_key) and optionally '*, params', not {signature}"
        ) from error
    return takes_params


_TYPES: dict[str, type] = {
    "int": int,
    "float": float,
    "str": str,
    "bool": bool,
    "bytes": bytes,
    "list": list,
    "dict": dict,
    "quantity": Quantity,
}


def param_types(params_schema: Mapping[str, Any] | None) -> dict[str, type] | None:
    """The declared types, given as types or by name."""
    if params_schema is None:
        return None
    types = {}
    for name, declared in params_schema.items():
        kind = _TYPES.get(declared) if isinstance(declared, str) else declared
        if kind not in _TYPES.values():
            raise ConfigurationError(
                f"the parameter '{name}' has the unknown type {declared!r}: "
                f"use one of {', '.join(_TYPES)}"
            )
        types[name] = kind
    return types


def coerce_param(name: str, value: Any, kind: type) -> Any:
    """The value in its declared type. Only lossless changes are made."""
    if kind is float and not isinstance(value, bool):
        if isinstance(value, float):
            return value
        try:
            whole = int_key(value)
        except TypeError:
            whole = None
        if whole is not None and int(float(whole)) == whole:
            return float(whole)
    elif kind is int and not isinstance(value, bool):
        try:
            return int_key(value)
        except TypeError:
            pass
    elif isinstance(value, kind) or (kind is list and isinstance(value, tuple)):
        return value
    # Not the value: it can be a secret that was given to the wrong parameter.
    found = type(value).__name__
    raise ConfigurationError(f"the parameter '{name}' must be {kind.__name__}, not {found}")


def resolve_params(
    params_schema: Mapping[str, Any] | None,
    defaults: Mapping[str, Any] | None,
    explicit: Mapping[str, Any] | None,
) -> dict[str, Any]:
    """The full parameters: typed, checked and with the defaults filled in.

    A source that declares neither types nor defaults takes any parameters.
    """
    types = param_types(params_schema)
    defaults, explicit = dict(defaults or {}), dict(explicit or {})
    if types is None and not defaults:
        return normalize_params(explicit, [], {})
    types = types or {}

    def typed(values: dict[str, Any]) -> dict[str, Any]:
        return {
            name: value
            if name not in types or (value is None and defaults.get(name, 0) is None)
            else coerce_param(name, value, types[name])
            for name, value in values.items()
        }

    required = [name for name in types if name not in defaults]
    return normalize_params(typed(defaults), required, typed(explicit))


def frozen(value: Any) -> Any:
    """A read-only view of parameters, safe to hand to several workers."""
    if isinstance(value, dict):
        return MappingProxyType({name: frozen(item) for name, item in value.items()})
    if isinstance(value, list):
        return tuple(frozen(item) for item in value)
    return value


@dataclass(frozen=True)
class Producer:
    """The code that fills a dataset, bound to its parameters."""

    split: Callable[[int, int], Any]
    create_worker: Callable[[], VirtualDatasetWorker]
    traits: WorkerTraits
    schema: pa.Schema | None = None
    #: The input datasets by role.
    inputs: Mapping[str, Any] = field(default_factory=dict)
    input_ranges: Callable[[int, int], Mapping[str, tuple[int, int]]] = lambda from_key, to_key: {}
    live_shards: Callable[[], Mapping[str, LiveShard]] = lambda: {"default": LiveShard()}
    #: The columns that tell records with the same key apart.
    identity: tuple[str, ...] = ()
