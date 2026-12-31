"""What is measured while a dataset is filled and published.

``VirtualDataset.status`` shows it. From the numbers one can tell whether a
publication waits for the source, for a proof, for the size or the time, for an
upload or for the transaction.
"""

from __future__ import annotations

import time
from collections import Counter, deque
from collections.abc import Iterable, Mapping
from typing import Any

from perper import _core

#: How many of the last submissions are shown.
_KEPT = 64

_WRITER = (
    "input_rows",
    "input_bytes",
    "memory_bytes",
    "peak_memory_bytes",
    "waiting_uploads",
    "waiting_upload_bytes",
)
_TRANSACTION = ("operation", "version", "files", "bytes", "seconds")

#: What is counted for a dataset over all of its runs.
_COUNTERS = (
    "split_calls",
    "retrieve_range_calls",
    "workers_started",
    "worker_failures",
    "worker_restarts",
    "live_sources_started",
    "live_source_failures",
    "redeliveries",
    "duplicate_reports",
    "rejected_reports",
    "retries",
    "replans",
    "input_rows",
    "input_bytes",
    "commits",
    "failed_commits",
    "conflicts",
    "fences",
    "revisions",
    "files_written",
    "bytes_written",
    "published_files",
    "published_rows",
    "submissions_by_size",
    "submissions_by_time",
    "submissions_by_end",
    "submissions_by_request",
    "proof_wait_seconds",
    "limit_wait_seconds",
    "upload_seconds",
    "publish_wait_seconds",
    "publish_seconds",
    "commit_seconds",
    "maintenance_runs",
    "maintenance_failures",
    "optimize_runs",
    "vacuum_runs",
    "files_merged",
    "bytes_rewritten",
    "files_deleted",
    "bytes_reclaimed",
)


def writer_stats(writer: _core.BatchWriter) -> dict[str, int]:
    """What a writer has received and holds now, also during an upload."""
    stats = writer.stats()
    return {name: getattr(stats, name) for name in _WRITER}


class Measures:
    """The measurements of one dataset over all of its runs."""

    def __init__(self) -> None:
        self.counts: Counter[str] = Counter()
        self._submissions: deque[dict[str, Any]] = deque(maxlen=_KEPT)
        self._last_transaction: dict[str, Any] | None = None
        self._peak_memory_bytes = 0
        #: How long the last request had to wait for its first ready keys.
        self.first_ready_seconds: float | None = None
        # The rows and bytes of the running attempts and captures that are counted.
        self._seen: dict[Any, tuple[int, int]] = {}

    def saw_writer(self, attempt: Any, stats: Mapping[str, int]) -> None:
        """Takes the numbers of a running attempt."""
        self._saw_input(attempt, stats["input_rows"], stats["input_bytes"])
        self._saw_peak(stats)

    def saw_live(self, source: Any, status: Mapping[str, Any]) -> None:
        """Takes the numbers of a live capture."""
        self._saw_input(source, status["rows"], status["bytes"])

    def forget(self, source: Any) -> None:
        """An attempt or a capture has ended. Its input stays counted."""
        self._seen.pop(source, None)

    def _saw_input(self, source: Any, rows: int, size: int) -> None:
        """The numbers of a source only grow, so those that arrive late change
        nothing."""
        seen_rows, seen_size = self._seen.get(source, (0, 0))
        if rows >= seen_rows:
            self.counts["input_rows"] += rows - seen_rows
            self.counts["input_bytes"] += size - seen_size
            self._seen[source] = rows, size

    def _saw_peak(self, stats: Mapping[str, int]) -> None:
        self._peak_memory_bytes = max(self._peak_memory_bytes, stats["peak_memory_bytes"])

    def published(
        self,
        submissions: Iterable[_core.Submission],
        arrived: Iterable[float],
        begin: float,
        report: _core.PublishReport | None,
    ) -> None:
        """Takes submissions after their transaction, which has failed if there
        is no ``report``. The moments are those of ``time.monotonic``."""
        seconds = time.monotonic() - begin
        self.counts["publish_seconds"] += seconds
        for index, (submission, moment) in enumerate(zip(submissions, arrived, strict=True)):
            is_refused = report is None or isinstance(report.submissions[index], BaseException)
            found = _describe(submission)
            found["publish_wait_seconds"] = begin - moment
            found["publish_seconds"] = seconds
            found["version"] = None if is_refused else report.version
            self._submissions.append(found)
            waits = ("proof_wait_seconds", "limit_wait_seconds", "upload_seconds")
            for name in (*waits, "publish_wait_seconds"):
                self.counts[name] += found[name]
            for reason in submission.reasons:
                self.counts[f"submissions_by_{reason}"] += 1
            if not is_refused:
                self.counts["published_files"] += len(found["files"])
                self.counts["published_rows"] += sum(part["rows"] for part in found["parts"])

    def committed(self, last: tuple[Any, ...] | None) -> None:
        """Takes the last transaction of the publisher."""
        if last is not None:
            self._last_transaction = dict(zip(_TRANSACTION, last, strict=True))

    def status(self, writers: Iterable[Mapping[str, int]] = ()) -> dict[str, Any]:
        """The measurements, with the ``writers`` that work now."""
        writers = list(writers)
        for stats in writers:
            self._saw_peak(stats)
        totals = {
            name: sum(stats[name] for stats in writers)
            for name in ("memory_bytes", "waiting_uploads", "waiting_upload_bytes")
        }
        return {
            "writing": {
                "writers": len(writers),
                **totals,
                "peak_memory_bytes": self._peak_memory_bytes,
            },
            "first_ready_seconds": self.first_ready_seconds,
            "submissions": list(self._submissions),
            "last_transaction": self._last_transaction,
            "counters": {name: self.counts.get(name, 0) for name in _COUNTERS},
        }


def _describe(submission: _core.Submission) -> dict[str, Any]:
    """Why a submission was made, what it confirms and what it took."""
    measures = submission.measures
    return {
        "generation": submission.attempt.generation,
        "attempt": submission.attempt.attempt,
        "reasons": submission.reasons,
        "parts": [
            {"partition": partition, "range": interval.as_closed(), "rows": rows}
            for partition, interval, rows in submission.parts
        ],
        "files": [
            {
                "target_bytes": measures.target_bytes,
                "estimated_bytes": estimate,
                "actual_bytes": file.size_bytes,
                "rows": file.record_count,
            }
            for file, estimate in zip(submission.files, measures.estimated_bytes, strict=True)
        ],
        "proof_wait_seconds": measures.proof_wait_seconds,
        "limit_wait_seconds": measures.limit_wait_seconds,
        "upload_seconds": measures.upload_seconds,
    }
