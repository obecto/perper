//! The exception types of the package.

use std::collections::HashMap;
use std::fmt::Display;

use pyo3::exceptions::{PyException, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyTuple, PyType};

static TYPES: PyOnceLock<HashMap<Kind, Py<PyType>>> = PyOnceLock::new();

/// What a failure means to the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Perper,
    Configuration,
    InvalidRange,
    SplitRange,
    Coordinator,
    Operator,
    Storage,
    UnsupportedSchema,
    InvalidInput,
    IdentityMismatch,
    Uncovered,
    VersionUnavailable,
    Uninitialized,
    Fenced,
    FactChanged,
    ConflictingContent,
    DeadlinePassed,
    LeaseLost,
}

/// The standard exception a type also belongs to.
#[derive(Clone, Copy)]
enum Standard {
    Value,
    Runtime,
}

/// Kind, name, parent kind, standard parent and documentation.
type Row = (
    Kind,
    &'static str,
    Option<Kind>,
    Option<Standard>,
    &'static str,
);

/// All types. A parent stands before its children.
const TABLE: [Row; 18] = {
    use Kind::*;
    use Standard::*;
    [
        (
            Perper,
            "PerperError",
            None,
            None,
            "The base of all errors of the package.",
        ),
        (
            Configuration,
            "ConfigurationError",
            Some(Perper),
            Some(Value),
            "A definition or a setting is invalid.",
        ),
        (
            InvalidRange,
            "InvalidRangeError",
            Some(Perper),
            Some(Value),
            "A reversed range or an empty interval.",
        ),
        (
            SplitRange,
            "SplitRangeError",
            Some(Perper),
            Some(Value),
            "`split_range` failed or returned parts that do not make up the range.",
        ),
        (
            Coordinator,
            "CoordinatorError",
            Some(Perper),
            Some(Runtime),
            "The coordinator refused a report or a request.",
        ),
        (
            Operator,
            "OperatorError",
            Some(Perper),
            Some(Runtime),
            "An operator refused an event or a saved state.",
        ),
        (
            Storage,
            "StorageError",
            Some(Perper),
            Some(Runtime),
            "Durable history could not be read or written.",
        ),
        (
            UnsupportedSchema,
            "UnsupportedSchemaError",
            Some(Storage),
            Some(Value),
            "A column type cannot be stored without loss.",
        ),
        (
            InvalidInput,
            "InvalidInputError",
            Some(Storage),
            Some(Value),
            "Rows or a proof of completeness break the contract of the writer.",
        ),
        (
            IdentityMismatch,
            "IdentityMismatchError",
            Some(Storage),
            None,
            "The table belongs to another definition.",
        ),
        (
            Uncovered,
            "UncoveredError",
            Some(Storage),
            None,
            "Some of the requested keys are not published.",
        ),
        (
            VersionUnavailable,
            "VersionUnavailableError",
            Some(Storage),
            None,
            "The requested table version cannot be read.",
        ),
        (
            Uninitialized,
            "UninitializedError",
            Some(Storage),
            None,
            "The dataset has no table yet.",
        ),
        (
            Fenced,
            "FencedError",
            Some(Storage),
            None,
            "Another writer has the role, or the whole table when `role` is `None`. `epoch` is \
             the epoch that was offered, `holder` who has it now.",
        ),
        (
            FactChanged,
            "FactChangedError",
            Some(Storage),
            None,
            "The fact `name` is `found`, not `expected`. `None` stands for an absent fact. What \
             was computed from the earlier value has to be computed again.",
        ),
        (
            ConflictingContent,
            "ConflictingContentError",
            Some(Storage),
            None,
            "Different content is already published for the same keys.",
        ),
        (
            DeadlinePassed,
            "DeadlinePassedError",
            Some(Storage),
            None,
            "Nothing was published, because the deadline had passed before the transaction.",
        ),
        (
            LeaseLost,
            "LeaseLostError",
            Some(Storage),
            None,
            "The store was out of reach for too long, so files are not protected any more. A \
             writer that gets it has ended, and a new one publishes what is missing.",
        ),
    ]
};

/// The attributes of the errors of a kind. They are `None` in an error that was
/// made without them.
fn attributes(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Fenced => &["role", "epoch", "holder"],
        Kind::FactChanged => &["name", "expected", "found"],
        _ => &[],
    }
}

fn types(py: Python<'_>) -> PyResult<&HashMap<Kind, Py<PyType>>> {
    TYPES.get_or_try_init(py, || {
        let mut types: HashMap<Kind, Py<PyType>> = HashMap::new();
        for (kind, name, parent, standard, doc) in TABLE {
            let parent = parent
                .and_then(|parent| types.get(&parent))
                .map(|parent| parent.bind(py).clone());
            let standard = standard.map(|standard| match standard {
                Standard::Value => py.get_type::<PyValueError>(),
                Standard::Runtime => py.get_type::<PyRuntimeError>(),
            });
            let mut bases: Vec<_> = parent.into_iter().chain(standard).collect();
            if bases.is_empty() {
                bases.push(py.get_type::<PyException>());
            }
            let members = PyDict::new(py);
            members.set_item("__module__", "perper._core")?;
            members.set_item("__doc__", doc)?;
            for name in attributes(kind) {
                members.set_item(name, py.None())?;
            }
            let created =
                py.get_type::<PyType>()
                    .call1((name, PyTuple::new(py, bases)?, members))?;
            types.insert(kind, created.cast_into::<PyType>()?.unbind());
        }
        Ok(types)
    })
}

/// Adds the exception types to the module.
pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let types = types(module.py())?;
    for (kind, name, ..) in TABLE {
        module.add(name, types.get(&kind))?;
    }
    Ok(())
}

/// A failure on its way to Python. Threads without the interpreter can make
/// it, and the exception is made where it is raised.
#[derive(Debug)]
pub(crate) struct Failure {
    kind: Kind,
    message: String,
    /// The values of the attributes of its kind, in their order.
    values: Vec<Value>,
}

#[derive(Debug, IntoPyObject)]
enum Value {
    Number(u64),
    Text(Option<String>),
}

impl From<Failure> for PyErr {
    fn from(failure: Failure) -> Self {
        Python::attach(|py| {
            let make = || -> PyResult<Self> {
                let Some(class) = types(py)?.get(&failure.kind) else {
                    return Ok(PyRuntimeError::new_err(failure.message));
                };
                let made = class.bind(py).call1((failure.message,))?;
                for (name, value) in attributes(failure.kind).iter().zip(failure.values) {
                    made.setattr(*name, value)?;
                }
                Ok(Self::from_value(made))
            };
            make().unwrap_or_else(|failure| failure)
        })
    }
}

/// A failure of the given kind.
pub(crate) fn error(kind: Kind, message: impl Display) -> Failure {
    Failure {
        kind,
        message: message.to_string(),
        values: Vec::new(),
    }
}

/// A failure of durable storage.
pub(crate) fn storage_error(failure: perper_delta::Error) -> Failure {
    use perper_delta::Error;
    let kind = match &failure {
        Error::InvalidConfig(_) | Error::NoConditionalPut(_) => Kind::Configuration,
        Error::UnsupportedSchema(_) => Kind::UnsupportedSchema,
        Error::IdentityMismatch { .. } => Kind::IdentityMismatch,
        Error::InvalidInput(_) => Kind::InvalidInput,
        Error::Uncovered { .. } => Kind::Uncovered,
        Error::InvalidRange(_) => Kind::InvalidRange,
        Error::VersionUnavailable { .. } => Kind::VersionUnavailable,
        Error::Uninitialized(_) => Kind::Uninitialized,
        Error::Fenced { .. } => Kind::Fenced,
        Error::FactChanged { .. } => Kind::FactChanged,
        Error::ConflictingContent { .. } => Kind::ConflictingContent,
        Error::DeadlinePassed => Kind::DeadlinePassed,
        Error::LeaseLost(_) => Kind::LeaseLost,
        _ => Kind::Storage,
    };
    let message = failure.to_string();
    let values = match failure {
        Error::Fenced {
            role,
            epoch,
            holder,
            ..
        } => vec![Value::Text(role), Value::Number(epoch), Value::Text(holder)],
        Error::FactChanged {
            name,
            expected,
            found,
        } => vec![
            Value::Text(Some(name)),
            Value::Text(expected),
            Value::Text(found),
        ],
        _ => Vec::new(),
    };
    Failure {
        kind,
        message,
        values,
    }
}
