"""Conversion between single records, data frames and Arrow batches.

A record is a pair of a key and a value. In a frame the key is the column
``key``; the index means nothing. A mapping spreads over columns by its field
names. Any other value is in the single column ``value``.

pandas and pyarrow are imported on first use, because importing them starts
threads.
"""

from __future__ import annotations

import operator
from collections.abc import Iterable, Mapping, Sequence
from typing import TYPE_CHECKING, Any

from perper.errors import ConfigurationError, InvalidInputError

if TYPE_CHECKING:
    import pandas as pd
    import pyarrow as pa

KEY = "key"
VALUE = "value"

_ARROW_TYPES = (bool, int, float, str, bytes)


def int_key(value: Any) -> int:
    """The key as an ``int``. Floats and booleans are refused, not rounded."""
    if isinstance(value, bool):
        raise TypeError("a key cannot be a bool")
    try:
        return operator.index(value)
    except TypeError:
        raise TypeError(f"a key must be an integer, not {type(value).__name__}") from None


def _to_series(values: list[Any]) -> pd.Series:
    """A column that keeps every value, and keeps ``None`` apart from NaN."""
    import pandas as pd
    import pyarrow as pa

    kinds = {type(value) for value in values if value is not None}
    if not kinds or (len(kinds) == 1 and kinds <= set(_ARROW_TYPES)):
        try:
            array = pa.array(values, from_pandas=False)
        except (pa.ArrowInvalid, OverflowError):
            # An integer of more than 64 bits stays a Python object.
            return pd.Series(values, dtype=object)
        return pd.Series(pd.arrays.ArrowExtensionArray(array))
    return pd.Series(values, dtype=object)


def rows_to_frame(rows: Sequence[tuple[Any, Any]]) -> pd.DataFrame:
    """One frame with the records in their order."""
    import pandas as pd

    if not rows:
        raise ValueError("a frame needs at least one record")
    values = [value for _, value in rows]
    columns = {KEY: _to_series([key for key, _ in rows])}
    if not any(isinstance(value, Mapping) for value in values):
        columns[VALUE] = _to_series(values)
        return pd.DataFrame(columns)
    names = list(values[0]) if isinstance(values[0], Mapping) else []
    for value in values:
        if not isinstance(value, Mapping) or value.keys() != set(names):
            raise InvalidInputError(
                "the values of one stream must all have the same fields: "
                f"{value!r} does not have exactly {names}"
            )
    if KEY in names or not names or names == [VALUE]:
        raise InvalidInputError(
            f"a value with the fields {names} cannot be told apart in a frame: "
            f"it needs a field, none may be called '{KEY}', and a single field "
            f"called '{VALUE}' has to be given as a plain value"
        )
    for name in names:
        columns[name] = _to_series([value[name] for value in values])
    return pd.DataFrame(columns)


def _to_list(series: pd.Series) -> list[Any]:
    import pandas as pd

    if isinstance(series.dtype, pd.ArrowDtype):
        return _arrow_values(series).to_pylist()
    if isinstance(series.dtype, pd.api.extensions.ExtensionDtype):
        pairs = zip(series.tolist(), series.isna(), strict=True)
        return [None if missing else value for value, missing in pairs]
    return [None if value is pd.NA else value for value in series.tolist()]


def check_frame(frame: Any) -> pd.DataFrame:
    """The frame itself, if it has the column ``key``."""
    import pandas as pd

    if not isinstance(frame, pd.DataFrame):
        raise InvalidInputError(f"expected a pandas.DataFrame, got {type(frame).__name__}")
    if list(frame.columns).count(KEY) != 1:
        raise InvalidInputError(
            f"a frame needs exactly one column '{KEY}'; it has {list(frame.columns)}"
        )
    return frame


def frame_rows(frame: pd.DataFrame) -> list[tuple[Any, Any]]:
    """The records of a frame."""
    keys = _to_list(check_frame(frame)[KEY])
    names = [name for name in frame.columns if name != KEY]
    if names == [VALUE]:
        return list(zip(keys, _to_list(frame[VALUE]), strict=True))
    columns = [_to_list(frame[name]) for name in names]
    if not columns:
        raise InvalidInputError(f"a frame needs a column besides '{KEY}'")
    values = (dict(zip(names, row, strict=True)) for row in zip(*columns, strict=True))
    return list(zip(keys, values, strict=True))


def batch_to_frame(batch: pa.RecordBatch, key_column: str) -> pd.DataFrame:
    """A frame over the memory of the batch, with the Arrow types."""
    import pandas as pd

    frame = batch.to_pandas(types_mapper=pd.ArrowDtype)
    return frame if key_column == KEY else frame.rename(columns={key_column: KEY})


def _arrow_values(series: pd.Series) -> pa.Array:
    import pyarrow as pa

    array = pa.array(series.array)
    return array.combine_chunks() if isinstance(array, pa.ChunkedArray) else array


def to_arrow(series: pd.Series, declared: pa.DataType | None) -> pa.Array:
    """The column as Arrow. NaN stays NaN; only a missing value is null."""
    import pandas as pd
    import pyarrow as pa

    if isinstance(series.dtype, pd.api.extensions.ExtensionDtype):
        array = _arrow_values(series)
    elif series.dtype == object:
        values = [None if value is pd.NA else value for value in series]
        array = pa.array(values, type=declared, from_pandas=False)
    else:
        array = pa.array(series.to_numpy(), from_pandas=False)
    if declared is not None and array.type != declared:
        array = array.cast(declared)
    return array


def key_field() -> pa.Field:
    """The column of the key of every durable dataset."""
    import pyarrow as pa

    return pa.field(KEY, pa.int64(), nullable=False)


def normalize_schema(schema: Any) -> pa.Schema:
    """The declared schema with the key as its first column.

    The key may be left out of a declaration.
    """
    import pyarrow as pa

    if not isinstance(schema, pa.Schema):
        raise ConfigurationError(f"a schema must be a pyarrow.Schema, not {type(schema).__name__}")
    declared = [field for field in schema if field.name == KEY]
    if declared and (len(declared) > 1 or declared[0].type != pa.int64()):
        raise ConfigurationError(f"the column '{KEY}' must be one int64 column")
    others = [field for field in schema if field.name != KEY]
    return pa.schema([key_field(), *others])


def infer_schema(frames: Iterable[Any]) -> pa.Schema | None:
    """The schema of the rows, or ``None`` while a column has only nulls."""
    import pyarrow as pa

    found: dict[str, pa.DataType] = {}
    for frame in frames:
        if isinstance(frame, (pa.RecordBatch, pa.Table)):
            types = {field.name: field.type for field in frame.schema}
        else:
            check_frame(frame)
            types = {name: to_arrow(frame[name], None).type for name in frame.columns}
        for name, kind in types.items():
            if pa.types.is_null(found.get(name, pa.null())):
                found[name] = kind
    if not found or any(pa.types.is_null(kind) for kind in found.values()):
        return None
    return normalize_schema(pa.schema(list(found.items())))


def to_batches(item: Any, schema: pa.Schema) -> list[pa.RecordBatch]:
    """The rows of a frame or of Arrow data with exactly the given columns."""
    import pyarrow as pa

    is_arrow = isinstance(item, (pa.RecordBatch, pa.Table))
    names = item.schema.names if is_arrow else list(check_frame(item).columns)
    if sorted(map(str, names)) != sorted(schema.names):
        raise InvalidInputError(
            f"the rows have the columns {names}, the dataset has {schema.names}"
        )
    if isinstance(item, pa.RecordBatch):
        item = pa.Table.from_batches([item])
    columns = []
    for field in schema:
        try:
            if is_arrow:
                column = item.column(field.name)
                if column.type != field.type:
                    column = column.cast(field.type)
            else:
                column = to_arrow(item[field.name], field.type)
        except (pa.ArrowInvalid, pa.ArrowTypeError, pa.ArrowNotImplementedError) as error:
            raise InvalidInputError(
                f"the column '{field.name}' cannot be stored as {field.type}: {error}"
            ) from error
        if column.null_count and not field.nullable:
            raise InvalidInputError(f"the column '{field.name}' may not have nulls")
        columns.append(column)
    return pa.table(columns, schema=schema).combine_chunks().to_batches()


def record_to_batch(record: tuple[Any, Any], schema: pa.Schema) -> pa.RecordBatch:
    """One record with exactly the given columns."""
    import pyarrow as pa

    key, value = record
    fields = value if isinstance(value, Mapping) else {VALUE: value}
    if len(fields) + 1 != len(schema) or KEY in fields or any(
        name != KEY and name not in fields for name in schema.names
    ):
        raise InvalidInputError(
            f"the record has the fields {list(fields)}, the dataset has {schema.names}"
        )
    columns = []
    for field in schema:
        content = int_key(key) if field.name == KEY else fields[field.name]
        if content is None and not field.nullable:
            raise InvalidInputError(f"the column '{field.name}' may not have nulls")
        try:
            columns.append(pa.array([content], type=field.type, from_pandas=False))
        except (pa.ArrowInvalid, pa.ArrowTypeError, pa.ArrowNotImplementedError) as error:
            raise InvalidInputError(
                f"the column '{field.name}' cannot be stored as {field.type}: {error}"
            ) from error
    return pa.RecordBatch.from_arrays(columns, schema=schema)


def item_rows(item: Any) -> list[tuple[Any, Any]]:
    """The records of a frame or of Arrow data."""
    import pyarrow as pa

    if isinstance(item, (pa.RecordBatch, pa.Table)):
        import pandas as pd

        item = item.to_pandas(types_mapper=pd.ArrowDtype)
    return frame_rows(item)


def first_key(item: Any) -> int:
    """The first key of a frame or of Arrow data with rows."""
    import pandas as pd

    column = item[KEY]
    return int_key(column.iloc[0] if isinstance(item, pd.DataFrame) else column[0].as_py())


def last_key(item: Any) -> Any:
    """The last key of what a source gives, or ``None`` when it has no rows."""
    if isinstance(item, tuple):
        if len(item) != 2:
            raise InvalidInputError(f"a record is a pair (key, value), got {item!r}")
        return int_key(item[0])
    import pandas as pd
    import pyarrow as pa

    if isinstance(item, pd.DataFrame):
        return int_key(check_frame(item)[KEY].iloc[-1]) if len(item) else None
    if isinstance(item, (pa.RecordBatch, pa.Table)):
        return int_key(item.column(KEY)[-1].as_py()) if item.num_rows else None
    raise InvalidInputError(
        "a source gives pairs (key, value), data frames or Arrow batches, not "
        f"{type(item).__name__}"
    )
