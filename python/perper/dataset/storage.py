"""Which storage a dataset uses."""

from __future__ import annotations

from perper._core import Storage, StorageConfig
from perper.errors import ConfigurationError

_default: Storage | StorageConfig | None = None


def set_default_storage(storage: Storage | StorageConfig | None) -> None:
    """The storage of datasets of this process that do not name one."""
    global _default
    if storage is not None and not isinstance(storage, (Storage, StorageConfig)):
        raise TypeError(f"expected a StorageConfig, got {type(storage).__name__}")
    _default = storage


def open_storage(storage: Storage | StorageConfig | None) -> Storage:
    """Opens the given storage, or else the default one."""
    chosen = _default if storage is None else storage
    if chosen is None:
        raise ConfigurationError(
            "no storage: pass storage=StorageConfig.local(...) or "
            "StorageConfig.s3(...), or call perper.set_default_storage"
        )
    if isinstance(chosen, Storage):
        return chosen
    if isinstance(chosen, StorageConfig):
        return Storage(chosen)
    raise TypeError(f"expected a StorageConfig, got {type(chosen).__name__}")
