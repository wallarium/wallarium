use crate::{
    Assignment, ClockSnapshot, Limits, PropertyId, ScriptError, TickInput, TransactionId, Vec3,
};

pub(crate) const MAX_SOURCE: usize = 4 * 1024 * 1024;
pub(crate) const MAX_REQUEST: usize = MAX_SOURCE + 256;
pub(crate) const MAX_RESPONSE: usize = 256;

pub(crate) enum Request {
    Prepare {
        source: String,
        input: TickInput,
        limits: Limits,
        number: bool,
    },
    Tick(TickInput),
    Accept {
        transaction: TransactionId,
        revision: u64,
    },
}
pub(crate) enum Response {
    Assignment(Assignment),
    Accepted,
    Fault(ScriptError),
}

pub(crate) fn prepare(source: &str, input: TickInput, limits: Limits) -> Vec<u8> {
    prepare_kind(source, input, limits, false)
}
pub(crate) fn prepare_number(source: &str, input: TickInput, limits: Limits) -> Vec<u8> {
    prepare_kind(source, input, limits, true)
}
fn prepare_kind(source: &str, input: TickInput, limits: Limits, number: bool) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(source.len() + 128);
    bytes.extend_from_slice(&[0, 0, 0, 0, 1]);
    if number {
        bytes[4] = 4;
    }
    put_input(&mut bytes, input);
    for value in [
        limits.source_bytes as u64,
        limits.heap_bytes as u64,
        limits.stack_bytes as u64,
        limits.init_budget.as_nanos() as u64,
        limits.tick_budget.as_nanos() as u64,
    ] {
        put_u64(&mut bytes, value);
    }
    bytes.extend_from_slice(source.as_bytes());
    frame(bytes)
}
pub(crate) fn tick(input: TickInput) -> Vec<u8> {
    let mut bytes = vec![0, 0, 0, 0, 2];
    put_input(&mut bytes, input);
    frame(bytes)
}
pub(crate) fn accept(transaction: TransactionId, revision: u64) -> Vec<u8> {
    let mut bytes = vec![0, 0, 0, 0, 3];
    put_transaction(&mut bytes, transaction);
    put_u64(&mut bytes, revision);
    frame(bytes)
}

pub(crate) fn decode_request(mut bytes: Vec<u8>) -> Result<Request, ()> {
    if bytes.len() > MAX_REQUEST {
        return Err(());
    }
    let mut cursor = Cursor::new(&bytes);
    let tag = cursor.byte()?;
    match tag {
        1 | 4 => {
            let input = cursor.input()?;
            let limits = Limits {
                source_bytes: usize::try_from(cursor.u64()?).map_err(|_| ())?,
                heap_bytes: usize::try_from(cursor.u64()?).map_err(|_| ())?,
                stack_bytes: usize::try_from(cursor.u64()?).map_err(|_| ())?,
                init_budget: std::time::Duration::from_nanos(cursor.u64()?),
                tick_budget: std::time::Duration::from_nanos(cursor.u64()?),
            };
            let start = cursor.offset;
            if bytes.len() - start > MAX_SOURCE {
                return Err(());
            }
            bytes.drain(..start);
            let source = String::from_utf8(bytes).map_err(|_| ())?;
            Ok(Request::Prepare {
                source,
                input,
                limits,
                number: tag == 4,
            })
        }
        2 => {
            let input = cursor.input()?;
            cursor.end()?;
            Ok(Request::Tick(input))
        }
        3 => {
            let transaction = cursor.transaction()?;
            let revision = cursor.u64()?;
            cursor.end()?;
            Ok(Request::Accept {
                transaction,
                revision,
            })
        }
        _ => Err(()),
    }
}

pub(crate) fn response(response: Response) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(96);
    bytes.extend_from_slice(&[0; 4]);
    match response {
        Response::Assignment(batch) => {
            bytes.push(1);
            put_transaction(&mut bytes, batch.transaction);
            for n in batch.value.components() {
                put_u64(&mut bytes, n.to_bits());
            }
        }
        Response::Accepted => bytes.push(2),
        Response::Fault(error) => {
            bytes.push(3);
            bytes.push(error_code(error));
        }
    }
    frame(bytes)
}
pub(crate) fn decode_response(bytes: &[u8]) -> Result<Response, ()> {
    if bytes.len() > MAX_RESPONSE {
        return Err(());
    }
    let mut cursor = Cursor::new(bytes);
    let response = match cursor.byte()? {
        1 => Response::Assignment(Assignment {
            transaction: cursor.transaction()?,
            value: cursor.vec3()?,
        }),
        2 => Response::Accepted,
        3 => Response::Fault(decode_error(cursor.byte()?)?),
        _ => return Err(()),
    };
    cursor.end()?;
    Ok(response)
}
pub(crate) fn error_code(error: ScriptError) -> u8 {
    match error {
        ScriptError::SourceLimit => 1,
        ScriptError::InvalidClock => 2,
        ScriptError::InvalidLimits => 3,
        ScriptError::InvalidResult => 4,
        ScriptError::UnsupportedAsync => 5,
        ScriptError::Engine => 6,
        ScriptError::MemoryLimit => 7,
        ScriptError::BudgetExceeded => 8,
        ScriptError::Stopped => 9,
        ScriptError::Busy => 10,
        ScriptError::Faulted => 11,
        ScriptError::StaleTransaction => 12,
        ScriptError::BudgetClockUnavailable => 13,
    }
}
pub(crate) fn decode_error(code: u8) -> Result<ScriptError, ()> {
    Ok(match code {
        1 => ScriptError::SourceLimit,
        2 => ScriptError::InvalidClock,
        3 => ScriptError::InvalidLimits,
        4 => ScriptError::InvalidResult,
        5 => ScriptError::UnsupportedAsync,
        6 => ScriptError::Engine,
        7 => ScriptError::MemoryLimit,
        8 => ScriptError::BudgetExceeded,
        9 => ScriptError::Stopped,
        10 => ScriptError::Busy,
        11 => ScriptError::Faulted,
        12 => ScriptError::StaleTransaction,
        13 => ScriptError::BudgetClockUnavailable,
        _ => return Err(()),
    })
}
fn frame(mut payload: Vec<u8>) -> Vec<u8> {
    let length = (payload.len() - 4) as u32;
    payload[..4].copy_from_slice(&length.to_le_bytes());
    payload
}

fn put_u64(bytes: &mut Vec<u8>, value: u64) {
    bytes.extend_from_slice(&value.to_le_bytes());
}
fn put_transaction(bytes: &mut Vec<u8>, id: TransactionId) {
    for value in [
        id.generation,
        id.sequence,
        id.base_revision,
        id.property.object,
        id.property.effect,
        id.property.pass,
    ] {
        put_u64(bytes, value);
    }
}
fn put_input(bytes: &mut Vec<u8>, input: TickInput) {
    put_transaction(bytes, input.transaction);
    for n in input.value.components() {
        put_u64(bytes, n.to_bits());
    }
    put_u64(bytes, input.clock.milliseconds());
}
struct Cursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}
impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }
    fn byte(&mut self) -> Result<u8, ()> {
        let byte = *self.bytes.get(self.offset).ok_or(())?;
        self.offset += 1;
        Ok(byte)
    }
    fn u64(&mut self) -> Result<u64, ()> {
        let end = self.offset.checked_add(8).ok_or(())?;
        let bytes = self.bytes.get(self.offset..end).ok_or(())?;
        self.offset = end;
        Ok(u64::from_le_bytes(bytes.try_into().map_err(|_| ())?))
    }
    fn transaction(&mut self) -> Result<TransactionId, ()> {
        Ok(TransactionId {
            generation: self.u64()?,
            sequence: self.u64()?,
            base_revision: self.u64()?,
            property: PropertyId {
                object: self.u64()?,
                effect: self.u64()?,
                pass: self.u64()?,
            },
        })
    }
    fn vec3(&mut self) -> Result<Vec3, ()> {
        Vec3::new(
            f64::from_bits(self.u64()?),
            f64::from_bits(self.u64()?),
            f64::from_bits(self.u64()?),
        )
        .map_err(|_| ())
    }
    fn input(&mut self) -> Result<TickInput, ()> {
        Ok(TickInput {
            transaction: self.transaction()?,
            value: self.vec3()?,
            clock: ClockSnapshot::new(self.u64()?).map_err(|_| ())?,
        })
    }
    fn end(&self) -> Result<(), ()> {
        if self.offset == self.bytes.len() {
            Ok(())
        } else {
            Err(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn input() -> TickInput {
        TickInput {
            transaction: TransactionId {
                generation: 2,
                sequence: 3,
                base_revision: 4,
                property: PropertyId {
                    object: 5,
                    effect: 6,
                    pass: 7,
                },
            },
            value: Vec3::new(0.1, 0.2, 0.3).expect("finite fixture"),
            clock: ClockSnapshot::new(8).expect("exact clock"),
        }
    }
    #[test]
    fn fixed_wire_roundtrips_and_rejects_truncation_and_trailing_bytes() {
        let original = input();
        let encoded = tick(original);
        assert_eq!(
            u32::from_le_bytes(encoded[..4].try_into().expect("header")) as usize,
            encoded.len() - 4
        );
        let Request::Tick(decoded) = decode_request(encoded[4..].to_vec()).expect("decode") else {
            panic!("tick tag");
        };
        assert_eq!(decoded, original);
        for length in 0..encoded.len() - 4 {
            assert!(decode_request(encoded[4..4 + length].to_vec()).is_err());
        }
        let mut trailing = encoded[4..].to_vec();
        trailing.push(0);
        assert!(decode_request(trailing).is_err());
        assert!(decode_request(vec![255]).is_err());
        let assignment = Assignment {
            transaction: original.transaction,
            value: original.value,
        };
        let encoded = response(Response::Assignment(assignment));
        let Response::Assignment(decoded) = decode_response(&encoded[4..]).expect("decode") else {
            panic!("assignment tag");
        };
        assert_eq!(decoded, assignment);
        assert!(decode_response(&vec![0; MAX_RESPONSE + 1]).is_err());
        assert!(decode_response(&[3, 255]).is_err());
    }
    #[test]
    fn budget_clock_fault_appends_wire_code_without_renumbering_existing_errors() {
        for (index, error) in [
            ScriptError::SourceLimit,
            ScriptError::InvalidClock,
            ScriptError::InvalidLimits,
            ScriptError::InvalidResult,
            ScriptError::UnsupportedAsync,
            ScriptError::Engine,
            ScriptError::MemoryLimit,
            ScriptError::BudgetExceeded,
            ScriptError::Stopped,
            ScriptError::Busy,
            ScriptError::Faulted,
            ScriptError::StaleTransaction,
            ScriptError::BudgetClockUnavailable,
        ]
        .into_iter()
        .enumerate()
        {
            let code = (index + 1) as u8;
            assert_eq!(error_code(error), code);
            assert_eq!(decode_error(code), Ok(error));
            let encoded = response(Response::Fault(error));
            assert!(
                matches!(decode_response(&encoded[4..]), Ok(Response::Fault(decoded)) if decoded == error)
            );
        }
        for code in [0, 14, 255] {
            assert!(decode_error(code).is_err());
            assert!(decode_response(&[3, code]).is_err());
        }
    }
    #[test]
    fn number_prepare_has_distinct_mode_without_changing_legacy_frames() {
        let source = "export function update(v){return v}";
        let vector = prepare(source, input(), Limits::default());
        let number = prepare_number(source, input(), Limits::default());
        assert_eq!(vector.len(), number.len());
        assert_eq!(vector[4], 1);
        assert_eq!(number[4], 4);
        assert_eq!(vector[5..], number[5..]);
        assert!(matches!(
            decode_request(vector[4..].to_vec()),
            Ok(Request::Prepare { number: false, .. })
        ));
        assert!(matches!(
            decode_request(number[4..].to_vec()),
            Ok(Request::Prepare { number: true, .. })
        ));
    }
    #[test]
    fn prepare_consumes_bounded_utf8_source_and_validates_numeric_input() {
        let encoded = prepare(
            "export function update(v){return v}",
            input(),
            Limits::default(),
        );
        let Request::Prepare {
            source,
            input: decoded,
            ..
        } = decode_request(encoded[4..].to_vec()).expect("decode")
        else {
            panic!("prepare tag");
        };
        assert_eq!(source, "export function update(v){return v}");
        assert_eq!(decoded, input());
        let mut encoded = tick(input());
        // Header4 + tag1 + transaction48: x component starts here.
        encoded[53..61].copy_from_slice(&f64::NAN.to_bits().to_le_bytes());
        assert!(decode_request(encoded[4..].to_vec()).is_err());
    }
}
