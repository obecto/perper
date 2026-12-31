//! The reference operator of spec §1.1: the sum of the last `N` measurements.
//!
//! For keys `1, 2, 3, 4` and values `2, 5, 4, 8` a window of three gives two
//! invalid results followed by `11` and `17`. The same code runs one event at
//! a time, in arbitrary batches, after a checkpoint restore and inside an
//! embedded plan without allocating.

use std::collections::BTreeMap;

use crate::graph::{
    Capabilities, DataType, FieldSpec, InputBinding, InputDelivery, Lookback, NodeKind, NodeSpec,
    RemoteIo, SchemaDescriptor,
};
use crate::identity::{params_digest, LogicalStreamId, LogicalStreamSpec, ParamMap, ParamValue};
use crate::operator::{
    Event, EventOperator, Interruption, InvalidReason, OperatorDescriptor, OperatorError,
    OutputSink, RestoreError, Validity,
};

/// The role of the single input.
pub const MEASUREMENTS_ROLE: &str = "measurements";

const CODE_VERSION: &str = "1";
const SCHEMA_VERSION: &str = "1";
const STATE_FORMAT_VERSION: u32 = 1;
const HEADER_LEN: usize = 17;
const VALUE_LEN: usize = 8;

/// The sum of the last `N` measurements of one input.
///
/// The window counts records, not key distance: with sparse keys it still
/// needs the `N - 1` preceding measurements. After an interruption `N` new
/// measurements are needed before a sum is valid again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RollingSum<const N: usize> {
    descriptor: OperatorDescriptor,
    input: LogicalStreamId,
    /// The last `filled` values in arrival order; slots past `filled` are unused.
    window: [i64; N],
    filled: usize,
    interrupted: bool,
}

/// The operator of the specification example.
pub type RollingSum3 = RollingSum<3>;

/// A window must hold at least one measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmptyWindow;

impl std::fmt::Display for EmptyWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "a rolling sum needs a window of at least one measurement"
        )
    }
}

impl std::error::Error for EmptyWindow {}

impl<const N: usize> RollingSum<N> {
    /// Builds the operator over the given input stream in a namespace.
    pub fn new(namespace: &str, input: LogicalStreamId) -> Result<Self, EmptyWindow> {
        if N == 0 {
            return Err(EmptyWindow);
        }
        let params: ParamMap = [("window".to_owned(), ParamValue::UInt64(N as u64))].into();
        let params_hash = params_digest(&params);
        let spec = LogicalStreamSpec {
            namespace: namespace.to_owned(),
            name: "rolling_sum".to_owned(),
            code_version: CODE_VERSION.to_owned(),
            schema_version: SCHEMA_VERSION.to_owned(),
            params,
            affecting_settings: ParamMap::new(),
            inputs: BTreeMap::from([(MEASUREMENTS_ROLE.to_owned(), input)]),
        };
        Ok(Self {
            descriptor: OperatorDescriptor {
                operator_id: spec.logical_stream_id(),
                code_version: CODE_VERSION.to_owned(),
                state_format_version: STATE_FORMAT_VERSION,
                params_hash,
            },
            input,
            window: [0; N],
            filled: 0,
            interrupted: false,
        })
    }

    /// The graph node of this operator, for planning and embedding checks.
    pub fn node_spec(&self) -> NodeSpec {
        let value = |name: &str, nullable| FieldSpec {
            name: name.to_owned(),
            data_type: DataType::Int64,
            unit: None,
            nullable,
        };
        NodeSpec {
            id: self.descriptor.operator_id,
            name: format!("rolling_sum[{N}]"),
            kind: NodeKind::Stateful,
            capabilities: Capabilities {
                supports_history: true,
                supports_live: true,
                supports_batches: true,
                supports_embedded: true,
                requires_full_range: false,
                is_python: false,
                remote_io: RemoteIo::None,
            },
            inputs: vec![InputBinding {
                role: MEASUREMENTS_ROLE.to_owned(),
                upstream: self.input,
                expected_schema: SchemaDescriptor {
                    fields: vec![value("value", false)],
                },
                lookback: Lookback::PrecedingRecords((N as u64).saturating_sub(1)),
                delivery: InputDelivery::Synchronous,
            }],
            output_schema: SchemaDescriptor {
                fields: vec![value("sum", true)],
            },
        }
    }

    /// How many measurements the window currently holds.
    pub fn filled(&self) -> usize {
        self.filled
    }

    /// The window after `value` arrives, without touching the state.
    fn pushed(&self, value: i64) -> ([i64; N], usize) {
        let mut window = self.window;
        let filled = if self.filled < N {
            self.filled.saturating_add(1)
        } else {
            window.rotate_left(1);
            N
        };
        if let Some(slot) = filled.checked_sub(1).and_then(|last| window.get_mut(last)) {
            *slot = value;
        }
        (window, filled)
    }
}

impl<const N: usize> EventOperator for RollingSum<N> {
    type Key = i64;
    type Input<'a> = i64;
    type Output<'o> = dyn OutputSink<i64, Validity<i64>> + 'o;

    fn descriptor(&self) -> &OperatorDescriptor {
        &self.descriptor
    }

    fn on_event(
        &mut self,
        event: &Event<i64, i64>,
        out: &mut Self::Output<'_>,
    ) -> Result<(), OperatorError> {
        if event.input.0 != 0 {
            return Err(OperatorError::UnknownInput(event.input));
        }
        let (window, filled) = self.pushed(event.value);
        let result = if filled < N {
            Validity::Invalid(if self.interrupted {
                InvalidReason::Interrupted
            } else {
                InvalidReason::InsufficientHistory
            })
        } else {
            let sum: i128 = window.iter().map(|value| i128::from(*value)).sum();
            Validity::Valid(i64::try_from(sum).map_err(|_| OperatorError::ArithmeticOverflow)?)
        };
        out.emit(event.position.key, result)?;
        self.window = window;
        self.filled = filled;
        self.interrupted &= filled < N;
        Ok(())
    }

    fn on_time(&mut self, _time: &i64, _out: &mut Self::Output<'_>) -> Result<(), OperatorError> {
        Ok(())
    }

    fn reset(&mut self, _interruption: &Interruption<i64>) {
        self.window = [0; N];
        self.filled = 0;
        self.interrupted = true;
    }

    fn snapshot(&self, payload: &mut Vec<u8>) {
        payload.extend_from_slice(&(N as u64).to_be_bytes());
        payload.extend_from_slice(&(self.filled as u64).to_be_bytes());
        payload.push(u8::from(self.interrupted));
        for value in self.window.iter().take(self.filled) {
            payload.extend_from_slice(&value.to_be_bytes());
        }
    }

    fn restore(&mut self, payload: &[u8]) -> Result<(), RestoreError> {
        let (header, values) = payload
            .split_at_checked(HEADER_LEN)
            .ok_or(RestoreError::CorruptState("truncated header"))?;
        let field = |start: usize| {
            header
                .get(start..start.saturating_add(8))
                .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
                .map(u64::from_be_bytes)
                .ok_or(RestoreError::CorruptState("truncated header"))
        };
        if field(0)? != N as u64 {
            return Err(RestoreError::CorruptState("window size differs"));
        }
        let filled = usize::try_from(field(8)?)
            .ok()
            .filter(|filled| *filled <= N)
            .ok_or(RestoreError::CorruptState("fill count exceeds the window"))?;
        let interrupted = match header.last() {
            Some(0) => false,
            Some(1) => true,
            _ => return Err(RestoreError::CorruptState("invalid interruption flag")),
        };
        if values.len() != filled.saturating_mul(VALUE_LEN) {
            return Err(RestoreError::CorruptState(
                "value count differs from the fill count",
            ));
        }
        let mut window = [0i64; N];
        for (slot, bytes) in window.iter_mut().zip(values.chunks_exact(VALUE_LEN)) {
            *slot = <[u8; VALUE_LEN]>::try_from(bytes)
                .map(i64::from_be_bytes)
                .map_err(|_| RestoreError::CorruptState("truncated value"))?;
        }
        self.window = window;
        self.filled = filled;
        self.interrupted = interrupted;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Digest;
    use crate::operator::{Emitted, InputPort, InterruptionReason, InterruptionScope};

    fn operator() -> RollingSum3 {
        RollingSum3::new("test", LogicalStreamId(Digest::from_bytes([9; 32]))).unwrap()
    }

    fn feed(operator: &mut RollingSum3, values: &[(i64, i64)]) -> Vec<Validity<i64>> {
        let mut out: Vec<Emitted<i64, Validity<i64>>> = Vec::new();
        for (key, value) in values {
            operator
                .on_event(&Event::new(InputPort(0), *key, 0, *value), &mut out)
                .unwrap();
        }
        out.into_iter().map(|emitted| emitted.value).collect()
    }

    #[test]
    fn specification_example() {
        let results = feed(&mut operator(), &[(1, 2), (2, 5), (3, 4), (4, 8)]);
        assert_eq!(
            results,
            vec![
                Validity::Invalid(InvalidReason::InsufficientHistory),
                Validity::Invalid(InvalidReason::InsufficientHistory),
                Validity::Valid(11),
                Validity::Valid(17),
            ]
        );
    }

    #[test]
    fn overflow_is_an_error_and_leaves_the_state_unchanged() {
        let mut operator = operator();
        feed(&mut operator, &[(1, i64::MAX), (2, 1)]);
        let before = operator.clone();
        let mut out: Vec<Emitted<i64, Validity<i64>>> = Vec::new();
        let error = operator.on_event(&Event::new(InputPort(0), 3, 0, 1), &mut out);
        assert_eq!(error, Err(OperatorError::ArithmeticOverflow));
        assert_eq!(operator, before);
        assert!(out.is_empty());
        assert_eq!(
            feed(&mut operator, &[(3, -1)]),
            vec![Validity::Valid(i64::MAX)]
        );
    }

    #[test]
    fn unknown_input_is_rejected() {
        let mut out: Vec<Emitted<i64, Validity<i64>>> = Vec::new();
        let error = operator().on_event(&Event::new(InputPort(1), 1, 0, 1), &mut out);
        assert_eq!(error, Err(OperatorError::UnknownInput(InputPort(1))));
    }

    #[test]
    fn reset_requires_a_full_new_window() {
        let mut operator = operator();
        feed(&mut operator, &[(1, 2), (2, 5), (3, 4)]);
        operator.reset(&Interruption {
            scope: InterruptionScope::AllState,
            reason: InterruptionReason::InputGap,
        });
        assert_eq!(
            feed(&mut operator, &[(4, 8), (5, 1), (6, 1), (7, 1)]),
            vec![
                Validity::Invalid(InvalidReason::Interrupted),
                Validity::Invalid(InvalidReason::Interrupted),
                Validity::Valid(10),
                Validity::Valid(3),
            ]
        );
    }

    #[test]
    fn snapshot_round_trips_at_every_fill_level() {
        let values = [(1, 2), (2, 5), (3, 4), (4, 8), (5, -3)];
        for taken in 0..=values.len() {
            let mut original = operator();
            feed(&mut original, &values[..taken]);
            let mut payload = Vec::new();
            original.snapshot(&mut payload);

            let mut restored = operator();
            restored.restore(&payload).unwrap();
            let mut again = Vec::new();
            restored.snapshot(&mut again);
            assert_eq!(payload, again);
            assert_eq!(
                feed(&mut restored, &values[taken..]),
                feed(&mut original, &values[taken..])
            );
        }
    }

    #[test]
    fn corrupt_state_is_rejected_without_changing_the_operator() {
        let mut reference = operator();
        feed(&mut reference, &[(1, 2), (2, 5)]);
        let mut payload = Vec::new();
        reference.snapshot(&mut payload);

        let mut other_window = Vec::new();
        RollingSum::<4>::new("test", LogicalStreamId(Digest::from_bytes([9; 32])))
            .unwrap()
            .snapshot(&mut other_window);

        let mut bad_flag = payload.clone();
        bad_flag[16] = 2;
        let mut bad_fill = payload.clone();
        bad_fill[15] = 4;
        let corrupt: [&[u8]; 6] = [
            &[],
            &payload[..16],
            &payload[..payload.len() - 1],
            &other_window,
            &bad_flag,
            &bad_fill,
        ];
        for bytes in corrupt {
            let mut target = reference.clone();
            assert!(matches!(
                target.restore(bytes),
                Err(RestoreError::CorruptState(_))
            ));
            assert_eq!(target, reference);
        }
    }

    #[test]
    fn identity_depends_on_window_and_input() {
        let input = LogicalStreamId(Digest::from_bytes([9; 32]));
        let three = RollingSum::<3>::new("test", input).unwrap();
        let four = RollingSum::<4>::new("test", input).unwrap();
        let other_input =
            RollingSum::<3>::new("test", LogicalStreamId(Digest::from_bytes([8; 32]))).unwrap();
        assert_ne!(
            three.descriptor().operator_id,
            four.descriptor().operator_id
        );
        assert_ne!(
            three.descriptor().params_hash,
            four.descriptor().params_hash
        );
        assert_ne!(
            three.descriptor().operator_id,
            other_input.descriptor().operator_id
        );
        assert_eq!(
            three.descriptor().params_hash,
            other_input.descriptor().params_hash
        );
        assert_eq!(RollingSum::<0>::new("test", input), Err(EmptyWindow));
    }
}
