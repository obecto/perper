"""Merging of small files and removal of old ones, in the background.

A cycle runs under the right to publish of whoever writes the table. The files
are merged beside new publications, and what a reader or a computation still
needs is never deleted. Nobody waits for it.
"""

from __future__ import annotations

import asyncio
import itertools
import logging
import time
from collections import Counter
from collections.abc import Iterable, Mapping
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, Protocol, runtime_checkable

from perper import _core
from perper._aio import end_tasks
from perper.errors import ConfigurationError, FencedError, PerperError

if TYPE_CHECKING:
    from perper._core import PublishConfig, Storage

#: The attempts of the maintenance, apart from those that write rows.
MAINTENANCE_ATTEMPTS = 1 << 42
_REPORTED = (
    "triggers",
    "small_files",
    "next_check_at",
    "files_before",
    "files_after",
    "bytes_before",
    "bytes_after",
    "stale_merges",
    "optimize_version",
    "deleted",
    "bytes_deleted",
    "in_flight",
    "pinned_versions",
    "checkpoint",
)


def _log() -> logging.Logger:
    return logging.getLogger("perper.dataset")


@dataclass(frozen=True)
class MaintenanceConfig:
    """When files are merged and how often this is looked at.

    How large a file becomes is the ``target_file_size_bytes`` of the dataset,
    and how long replaced files stay readable is its ``retention``.
    """

    #: How many new small files start a merge. One without room beside it in key
    #: order does not count for the others. The default is 32.
    min_small_files: int | None = None
    #: After how many seconds a small file starts it alone. The default is a day.
    max_small_file_age: float | None = None
    #: After how many versions a Delta checkpoint is written, 0 for never.
    checkpoint_interval: int | None = None
    #: How many seconds pass between two looks at a table. One comes earlier
    #: when the age of a file asks for it, and at once when a publication leaves
    #: files to merge. Only in a store of objects, what is published without this
    #: backend is found by the regular look.
    check_interval: float = 300.0
    #: How many seconds pass between two comparisons of the catalog with the
    #: tables. ``None`` for never.
    catalog_interval: float | None = 86_400.0
    #: Keys that no merged data file may cross: rows before such a key and rows
    #: from it on stay in separate files. A file that holds both already is not
    #: merged. This is no property of the table, so whoever maintains it has to
    #: give the same keys. The default is none.
    separating_keys: tuple[int, ...] = ()

    def __post_init__(self) -> None:
        for name in ("check_interval", "catalog_interval"):
            value = getattr(self, name)
            if value is not None and value <= 0:
                raise ConfigurationError(f"{name} must be positive")


def next_merge(
    snapshot: _core.Snapshot, publish: PublishConfig, config: MaintenanceConfig
) -> float | None:
    """When there is something to merge, as seconds since the epoch."""
    merges, due = snapshot.plan_merges(
        publish,
        min_small_files=config.min_small_files,
        max_small_file_age=config.max_small_file_age,
        separating_keys=config.separating_keys,
    )
    return time.time() if merges else due


class Upkeep:
    """The cycles of one table under one publisher."""

    def __init__(self, publisher: _core.Publisher, counts: Counter[str]) -> None:
        self._publisher = publisher
        self._numbers = itertools.count(MAINTENANCE_ATTEMPTS)
        self._counts = counts
        self.running: asyncio.Future[dict[str, Any]] | None = None
        #: What the last cycle has done.
        self.last: dict[str, Any] | None = None

    async def run(
        self,
        config: MaintenanceConfig,
        publish: PublishConfig,
        ended_attempts: Iterable[_core.AttemptId],
    ) -> dict[str, Any]:
        """One cycle. Those who ask while it runs share it."""
        if self.running is None or self.running.done():
            cycle = self._cycle(config, publish, list(ended_attempts))
            self.running = asyncio.ensure_future(cycle)
        return await asyncio.shield(self.running)

    async def _cycle(
        self, config: MaintenanceConfig, publish: PublishConfig, ended: list[_core.AttemptId]
    ) -> dict[str, Any]:
        self._counts["maintenance_runs"] += 1
        try:
            report = await _core.Maintenance(
                self._publisher,
                min_small_files=config.min_small_files,
                max_small_file_age=config.max_small_file_age,
                checkpoint_interval=config.checkpoint_interval,
                separating_keys=config.separating_keys,
            ).run(next(self._numbers), publish=publish, ended_attempts=ended)
        except Exception as error:
            self._counts["maintenance_failures"] += 1
            self._counts["fences"] += isinstance(error, FencedError)
            raise
        found = {name: getattr(report, name) for name in _REPORTED}
        self._counts.update(
            optimize_runs=report.optimize_version is not None,
            vacuum_runs=1,
            files_merged=report.files_before,
            bytes_rewritten=report.bytes_after,
            files_deleted=len(report.deleted),
            bytes_reclaimed=report.bytes_deleted,
        )
        self.last = found
        return found


class Maintained(Protocol):
    """A table that can be maintained: a ``VirtualDataset`` or a
    ``CanonicalWriter``."""

    async def maintain(self, config: MaintenanceConfig) -> dict[str, Any] | None: ...


@runtime_checkable
class Watched(Protocol):
    """A table that also tells when something was published. Both classes do."""

    async def wait_published(self, seen: Any) -> Any: ...

    async def next_merge(self, config: MaintenanceConfig) -> float | None: ...


class MaintenanceRunner:
    """Maintains tables until it is stopped, one after another::

        runner = MaintenanceRunner({"readings": dataset}, catalogs=[storage])
        await runner.run(stop)

    Every cycle goes through the backend of the dataset, so it uses the same
    right to publish as the running work. A publication that leaves files to
    merge starts one at once. A failure is reported and tried again after the
    ``check_interval``.
    """

    def __init__(
        self,
        tables: Mapping[str, Maintained],
        config: MaintenanceConfig | None = None,
        *,
        catalogs: Iterable[Storage] = (),
    ) -> None:
        self._tables = dict(tables)
        self._config = config or MaintenanceConfig()
        self._catalogs = list(catalogs)
        # When each table is looked at again, as seconds since the epoch.
        self._due = dict.fromkeys(self._tables, 0.0)
        self._catalog_due = 0.0
        # What a publication has brought forward since the last look began.
        self._early: dict[str, float] = {}
        self._hurry = asyncio.Event()
        self._reports: dict[str, dict[str, Any]] = {}
        self._errors: dict[str, str] = {}
        self.counts: Counter[str] = Counter()

    async def run(self, stop: asyncio.Event) -> None:
        """Does what is due, until ``stop`` is set."""
        stopping = asyncio.ensure_future(stop.wait())
        watching = [
            asyncio.ensure_future(self._watch(name, table))
            for name, table in self._tables.items()
            if isinstance(table, Watched)
        ]
        try:
            while not stop.is_set():
                self._hurry.clear()
                await self.run_due(stop)
                due = [self._next(name) for name in self._tables]
                if self._catalogs and self._config.catalog_interval is not None:
                    due.append(self._catalog_due)
                hurry = asyncio.ensure_future(self._hurry.wait())
                try:
                    await asyncio.wait(
                        {stopping, hurry, *watching},
                        timeout=max(0.0, min(due) - time.time()) if due else None,
                        return_when=asyncio.FIRST_COMPLETED,
                    )
                finally:
                    await end_tasks(hurry)
                for watch in watching:
                    if watch.done():
                        watch.result()  # It ends only with a defect.
        finally:
            await end_tasks(stopping, *watching)

    async def _watch(self, name: str, table: Watched) -> None:
        """Looks after every publication whether files can be merged now."""
        seen = None
        while True:
            try:
                seen = await table.wait_published(seen)
                due = await table.next_merge(self._config)
            except PerperError as error:
                # The regular look reports it, if it is still so by then.
                _log().warning("the publications of %r are not watched: %s", name, error)
                await asyncio.sleep(self._config.check_interval)
                continue
            # What has failed waits for its next turn.
            if due is not None and name not in self._errors:
                self._early[name] = due
                self._hurry.set()

    def _next(self, name: str) -> float:
        """When a table is looked at again."""
        return min(self._due[name], self._early.get(name, self._due[name]))

    async def run_due(self, stop: asyncio.Event | None = None) -> None:
        """Does what is due now."""
        for name, table in self._tables.items():
            if self._next(name) > time.time() or (stop is not None and stop.is_set()):
                continue
            self._early.pop(name, None)
            report = await self._maintain(name, table)
            next_look = time.time() + self._config.check_interval
            if name in self._errors:
                self._early.pop(name, None)
            asked_for = report and report["next_check_at"]
            if asked_for and time.time() < asked_for < next_look:
                next_look = asked_for
            self._due[name] = next_look
        interval = self._config.catalog_interval
        if self._catalogs and interval is not None and self._catalog_due <= time.time():
            for storage in self._catalogs:
                await self._recover_catalog(storage)
            self._catalog_due = time.time() + interval

    async def _maintain(self, name: str, table: Maintained) -> dict[str, Any] | None:
        self.counts["cycles"] += 1
        try:
            report = await table.maintain(self._config)
        except PerperError as error:
            self.counts["failures"] += 1
            self._errors[name] = f"{type(error).__name__}: {error}"
            _log().warning("the maintenance of %r failed: %s", name, error)
            return None
        self._errors.pop(name, None)
        if report is not None:
            self._reports[name] = report
        return report

    async def _recover_catalog(self, storage: Storage) -> None:
        try:
            found = await _core.Catalog(storage).recover_catalog()
        except PerperError as error:
            self.counts["failures"] += 1
            self._errors[storage.location] = f"{type(error).__name__}: {error}"
            _log().warning("the catalog of %s was not compared: %s", storage.location, error)
            return
        self._errors.pop(storage.location, None)
        self.counts["catalog_recoveries"] += 1
        self.counts["catalog_entries_restored"] += len(found.restored)
        for path, reason in found.failed:
            _log().warning("the table %s cannot be listed in the catalog: %s", path, reason)

    def status(self) -> dict[str, Any]:
        """The last cycle of every table, the errors, and when it goes on."""
        return {
            "reports": dict(self._reports),
            "errors": dict(self._errors),
            "next_check_at": {name: self._next(name) for name in self._tables},
            **self.counts,
        }
