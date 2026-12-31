"""The errors of Perper.

Every error is a :class:`PerperError` and also belongs to the standard type a
caller would expect, such as ``ValueError`` for a reversed range.
"""

from perper._core import (
    ConfigurationError,
    ConflictingContentError,
    CoordinatorError,
    DeadlinePassedError,
    FactChangedError,
    FencedError,
    IdentityMismatchError,
    InvalidInputError,
    InvalidRangeError,
    LeaseLostError,
    OperatorError,
    PerperError,
    SplitRangeError,
    StorageError,
    UncoveredError,
    UninitializedError,
    UnsupportedSchemaError,
    VersionUnavailableError,
)


class UnsupportedOperationError(PerperError, NotImplementedError):
    """The stream or the source does not offer the operation."""


class MissingProducerError(PerperError, RuntimeError):
    """Keys are missing and this process has no code that can produce them."""


class DefinitionConflictError(ConfigurationError):
    """One name and version was given two different meanings."""


class UnknownDatasetError(ConfigurationError, LookupError):
    """No definition was registered under the name or the version."""


class ResourcesUnavailableError(PerperError, TimeoutError):
    """The cluster had no place for a process in the time that was allowed."""


class RetrievalError(PerperError, RuntimeError):
    """A source failed. The original error is the ``__cause__``.

    From the start of the request everything up to ``safe_through`` is covered.
    It is ``None`` when the start is not. Declared gaps count as covered.
    """

    def __init__(
        self, message: str, dataset_id: str, partition: str, safe_through: int | None
    ) -> None:
        super().__init__(message)
        self.dataset_id = dataset_id
        self.partition = partition
        self.safe_through = safe_through

    def __reduce__(self):
        return type(self), (
            self.args[0],
            self.dataset_id,
            self.partition,
            self.safe_through,
        )


__all__ = [
    "ConfigurationError",
    "ConflictingContentError",
    "CoordinatorError",
    "DeadlinePassedError",
    "DefinitionConflictError",
    "FactChangedError",
    "FencedError",
    "IdentityMismatchError",
    "InvalidInputError",
    "InvalidRangeError",
    "LeaseLostError",
    "MissingProducerError",
    "OperatorError",
    "PerperError",
    "ResourcesUnavailableError",
    "RetrievalError",
    "SplitRangeError",
    "StorageError",
    "UncoveredError",
    "UninitializedError",
    "UnknownDatasetError",
    "UnsupportedOperationError",
    "UnsupportedSchemaError",
    "VersionUnavailableError",
]
