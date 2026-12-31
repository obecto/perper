"""What tells records with the same key apart."""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

from perper import _frames

if TYPE_CHECKING:
    import pyarrow as pa


def _hashable(value: Any) -> Any:
    if isinstance(value, float):
        return "nan" if value != value else (value, str(value))  # Tells -0.0 from 0.0.
    if isinstance(value, dict):
        return tuple((name, _hashable(item)) for name, item in value.items())
    if isinstance(value, list):
        return tuple(_hashable(item) for item in value)
    return value


def row_names(batch: pa.RecordBatch, identity: tuple[str, ...]) -> list[tuple[Any, Any]]:
    """Every row as its name and its content. The name is the key with the
    columns of the identity or, without any, the whole content."""
    columns = {
        name: [_hashable(value) for value in batch.column(name).to_pylist()]
        for name in batch.schema.names
    }
    rows = list(zip(*columns.values(), strict=True))
    if not identity:
        return [(row, row) for row in rows]
    names = zip(columns[_frames.KEY], *(columns[name] for name in identity), strict=True)
    return list(zip(names, rows, strict=True))
