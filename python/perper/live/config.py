"""The settings of live capture."""

from __future__ import annotations

from dataclasses import dataclass

from perper.errors import ConfigurationError


@dataclass(frozen=True)
class LiveConfig:
    """How live records are kept until they are published.

    ``journal_dir`` is a directory of this machine. Every record is synced to a
    journal there before anyone sees it, so a crash loses nothing that was
    delivered. With ``None`` there is no journal. This is allowed only for a
    source with history, which then gives again what was lost. Late records for
    published keys are the exception: this process remembers for which keys they
    are not published, and the next capture in it reads these keys again. With
    Ray it is the process of the coordinator, which does not end before that by
    itself and outlives a crash of the actor that captures. When the process is
    lost, nobody knows of these keys.

    After a late record the source goes on only when it is in the journal or
    remembered in this way.
    """

    journal_dir: str | None
    #: The most that may wait for publication: the size of the journal on the
    #: disk or, without one, of the records in memory. It is never exceeded.
    #: What does not fit is a declared gap, or is read again from the history.
    unpublished_bytes: int = 1 << 30
    #: How much of the recent past is kept in memory for all subscribers. One
    #: that falls further behind continues from the storage.
    buffer_bytes: int = 64 << 20
    #: How far apart, in seconds, the clock of the day and the monotonic clock
    #: may move between two readings that still complete a key.
    clock_tolerance: float = 0.1
    #: How long to wait before a source that failed is started again.
    restart_delay: float = 1.0
    #: How long to wait before a failed publication is repeated.
    retry_delay: float = 1.0
    #: How long the source goes on after the last subscriber has left.
    linger: float = 5.0
    #: After how long without a sign a subscriber counts as gone.
    lease_timeout: float = 30.0
    #: How often a subscriber compares the versions of the table, in case a
    #: notice about late rows did not reach it.
    check_interval: float = 30.0

    def __post_init__(self) -> None:
        for name in ("unpublished_bytes", "buffer_bytes", "lease_timeout", "check_interval"):
            if getattr(self, name) <= 0:
                raise ConfigurationError(f"{name} must be positive")
        for name in ("clock_tolerance", "restart_delay", "retry_delay", "linger"):
            if getattr(self, name) < 0:
                raise ConfigurationError(f"{name} must not be negative")
