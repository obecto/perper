"""Perper: define a stream once, and read it live, from history or in Rust.

Importing the package starts nothing: no threads, no cluster, no storage and no
change of the logging.
"""

from perper._core import (
    CACHE_COPIES_FOLDER,
    CoverageSet,
    Interval,
    LogicalStreamId,
    LogicalStreamSpec,
    ParamValue,
    PublishConfig,
    Quantity,
    Storage,
    StorageConfig,
    forget_loaded_versions,
)
from perper.catalog import DatasetResolver, resolver
from perper.dataset import (
    DatasetVersion,
    EditionLease,
    LocalBackend,
    PartInfo,
    VirtualDataset,
    VirtualDatasetStream,
    VirtualDatasetWorker,
    VirtualStreamDataset,
    WorkerContext,
    set_default_storage,
)
from perper.errors import (
    ConfigurationError,
    DefinitionConflictError,
    InvalidRangeError,
    MissingProducerError,
    PerperError,
    RetrievalError,
    SplitRangeError,
    StorageError,
    UncoveredError,
    UnknownDatasetError,
    UnsupportedOperationError,
    VersionUnavailableError,
)
from perper.stream import (
    IntKeyVirtualStream,
    RollingSum3Stream,
    StreamClient,
    StreamCombiner,
    VirtualStream,
)

__version__ = "2.0.0a1"

__all__ = [
    "CACHE_COPIES_FOLDER",
    "ConfigurationError",
    "CoverageSet",
    "DatasetResolver",
    "DatasetVersion",
    "DefinitionConflictError",
    "EditionLease",
    "IntKeyVirtualStream",
    "Interval",
    "InvalidRangeError",
    "LocalBackend",
    "LogicalStreamId",
    "LogicalStreamSpec",
    "MissingProducerError",
    "ParamValue",
    "PartInfo",
    "PerperError",
    "PublishConfig",
    "Quantity",
    "RetrievalError",
    "RollingSum3Stream",
    "SplitRangeError",
    "Storage",
    "StorageConfig",
    "StorageError",
    "StreamClient",
    "StreamCombiner",
    "UncoveredError",
    "UnknownDatasetError",
    "UnsupportedOperationError",
    "VersionUnavailableError",
    "VirtualDataset",
    "VirtualDatasetStream",
    "VirtualDatasetWorker",
    "VirtualStream",
    "VirtualStreamDataset",
    "WorkerContext",
    "forget_loaded_versions",
    "resolver",
    "set_default_storage",
]
