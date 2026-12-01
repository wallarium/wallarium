//! Nonblocking supervised transport for an atomic string batch. This separate
//! diagnostic mode leaves the existing Vec3 wire protocol unchanged.
use crate::{
    ClockSnapshot, MAX_TEXT_BYTES, MAX_TEXT_PROGRAMS, MAX_TEXT_SOURCE_BYTES, Retirement,
    ScriptError, TextBatch, TextBatchVm, TextProgram, TextProperty, TextTransaction, WorkerError,
};
use std::{
    io::{self, Read, Write},
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
use wlr_process::supervisor::Supervised;

const MAX_REQUEST: usize =
    MAX_TEXT_PROGRAMS * (MAX_TEXT_SOURCE_BYTES + MAX_TEXT_BYTES + 16384 + 8) + 64;
const MAX_RESPONSE: usize = MAX_TEXT_PROGRAMS * (MAX_TEXT_BYTES + 4) + 64;
const PREPARE_ALLOWANCE: Duration = Duration::from_secs(2);
const TICK_ALLOWANCE: Duration = Duration::from_millis(500);

#[derive(Debug)]
pub enum TextWorkerEvent {
    Candidate(TextBatch),
    Accepted,
}
#[derive(Clone, Copy, Debug)]
enum State {
    Working {
        transaction: TextTransaction,
        clock: ClockSnapshot,
    },
    Candidate(TextTransaction),
    Accepting {
        transaction: TextTransaction,
        revision: u64,
    },
    Ready {
        previous: TextTransaction,
        revision: u64,
    },
    Retiring,
    Reaped,
}
#[derive(Debug)]
#[must_use = "retain the child owner until retirement is Reaped"]
pub struct TextWorker {
    child: Supervised,
    state: State,
    request: Vec<u8>,
    written: usize,
    response: Vec<u8>,
    deadline: Instant,
    fault: Option<WorkerError>,
    programs: usize,
}
impl TextWorker {
    pub fn spawn(
        executable: &Path,
        programs: &[TextProgram],
        transaction: TextTransaction,
        clock: ClockSnapshot,
    ) -> Result<Self, WorkerError> {
        if !executable.is_absolute() {
            return Err(WorkerError::InvalidExecutable);
        }
        if programs.is_empty()
            || programs.len() > MAX_TEXT_PROGRAMS
            || transaction.generation == 0
            || transaction.sequence != 1
            || transaction.base_revision != 0
        {
            return Err(WorkerError::InvalidInput);
        }
        let mut request = vec![0];
        put_id(&mut request, transaction);
        put_u64(&mut request, clock.milliseconds());
        put_u32(&mut request, programs.len());
        for program in programs {
            if program.source.is_empty()
                || program.source.len() > MAX_TEXT_SOURCE_BYTES
                || program.initial.len() > MAX_TEXT_BYTES
                || program.initial.contains('\0')
            {
                return Err(WorkerError::InvalidInput);
            }
            put_string(&mut request, &program.source);
            put_string(&mut request, &program.initial);
            crate::runtime::text::validate_properties(&program.properties)
                .map_err(WorkerError::Script)?;
            put_u32(&mut request, program.properties.len());
            for (name, value) in &program.properties {
                put_string(&mut request, name);
                match value {
                    TextProperty::Checkbox(value) => {
                        request.push(u8::from(*value));
                    }
                    TextProperty::Text(value) => {
                        request.push(2);
                        put_string(&mut request, value);
                    }
                }
            }
        }
        let child = Supervised::spawn_piped(
            Command::new(executable)
                .arg("--text-batch")
                .env("TZ", "UTC"),
            &super::worker::LIVE_PROFILE,
        )
        .map_err(|_| WorkerError::Spawn)?;
        let mut worker = Self {
            child,
            state: State::Working { transaction, clock },
            request: frame(request),
            written: 0,
            response: Vec::with_capacity(MAX_RESPONSE + 4),
            deadline: Instant::now() + PREPARE_ALLOWANCE,
            fault: None,
            programs: programs.len(),
        };
        let setup = worker
            .child
            .set_pipes_nonblocking()
            .map_err(|_| WorkerError::Pipe);
        if let Err(error) = setup {
            worker.retire(error);
        }
        Ok(worker)
    }
    pub fn tick(
        &mut self,
        transaction: TextTransaction,
        clock: ClockSnapshot,
    ) -> Result<(), WorkerError> {
        let State::Ready { previous, revision } = self.state else {
            return Err(WorkerError::Busy);
        };
        if transaction.generation != previous.generation
            || previous.sequence.checked_add(1) != Some(transaction.sequence)
            || transaction.base_revision != revision
        {
            self.retire(WorkerError::StaleTransaction);
            return Err(WorkerError::StaleTransaction);
        }
        let mut request = vec![1];
        put_id(&mut request, transaction);
        put_u64(&mut request, clock.milliseconds());
        self.admit(request, State::Working { transaction, clock });
        Ok(())
    }
    /// Call only after all values and resources have been committed together.
    pub fn accept(
        &mut self,
        transaction: TextTransaction,
        revision: u64,
    ) -> Result<(), WorkerError> {
        let State::Candidate(expected) = self.state else {
            return Err(WorkerError::Busy);
        };
        if transaction != expected || revision <= transaction.base_revision {
            self.retire(WorkerError::StaleTransaction);
            return Err(WorkerError::StaleTransaction);
        }
        let mut request = vec![2];
        put_id(&mut request, transaction);
        put_u64(&mut request, revision);
        self.admit(
            request,
            State::Accepting {
                transaction,
                revision,
            },
        );
        Ok(())
    }
    fn admit(&mut self, request: Vec<u8>, state: State) {
        self.request = frame(request);
        self.written = 0;
        self.response.clear();
        self.state = state;
        self.deadline = Instant::now() + TICK_ALLOWANCE;
    }
    pub fn deadline(&self) -> Option<Instant> {
        if matches!(self.state, State::Working { .. } | State::Accepting { .. }) {
            Some(self.deadline)
        } else {
            None
        }
    }
    /// Work per poll is at most64KiB outbound and one bounded response inbound.
    pub fn poll(&mut self) -> Result<Option<TextWorkerEvent>, WorkerError> {
        if let Some(error) = self.fault {
            return Err(error);
        }
        if !matches!(self.state, State::Working { .. } | State::Accepting { .. }) {
            return Ok(None);
        }
        let result = self.poll_inner();
        if let Err(error) = result {
            self.retire(error);
        }
        result
    }
    fn poll_inner(&mut self) -> Result<Option<TextWorkerEvent>, WorkerError> {
        if Instant::now() >= self.deadline && self.written < self.request.len() {
            return Err(WorkerError::Timeout);
        }
        if self.written < self.request.len() {
            let end = (self.written + 64 * 1024).min(self.request.len());
            match self
                .child
                .stdin_mut()
                .ok_or(WorkerError::Pipe)?
                .write(&self.request[self.written..end])
            {
                Ok(0) => return Err(WorkerError::Exited),
                Ok(n) => self.written += n,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return Err(WorkerError::Pipe),
            }
        }
        let mut buffer = [0; MAX_RESPONSE + 4];
        let remaining = buffer
            .len()
            .checked_sub(self.response.len())
            .filter(|n| *n > 0)
            .ok_or(WorkerError::Protocol)?;
        match self
            .child
            .stdout_mut()
            .ok_or(WorkerError::Pipe)?
            .read(&mut buffer[..remaining])
        {
            Ok(0) => return Err(WorkerError::Exited),
            Ok(n) => self.response.extend_from_slice(&buffer[..n]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => return Err(WorkerError::Pipe),
        }
        if self.response.len() >= 4 {
            let length = u32::from_le_bytes(
                self.response[..4]
                    .try_into()
                    .map_err(|_| WorkerError::Protocol)?,
            ) as usize;
            if length == 0 || length > MAX_RESPONSE || self.response.len() > length + 4 {
                return Err(WorkerError::Protocol);
            }
            if self.response.len() == length + 4 {
                let mut reader = Reader(&self.response[4..]);
                let event = match reader.byte()? {
                    0 => {
                        let State::Working { transaction, clock } = self.state else {
                            return Err(WorkerError::Protocol);
                        };
                        if reader.id()? != transaction
                            || reader.u64()? != clock.milliseconds()
                            || reader.u32()? != self.programs
                        {
                            return Err(WorkerError::Protocol);
                        }
                        let mut values = Vec::with_capacity(self.programs);
                        for _ in 0..self.programs {
                            values.push(reader.string(MAX_TEXT_BYTES, true)?);
                        }
                        self.state = State::Candidate(transaction);
                        TextWorkerEvent::Candidate(TextBatch {
                            transaction,
                            clock,
                            values,
                        })
                    }
                    1 => {
                        let State::Accepting {
                            transaction,
                            revision,
                        } = self.state
                        else {
                            return Err(WorkerError::Protocol);
                        };
                        self.state = State::Ready {
                            previous: transaction,
                            revision,
                        };
                        TextWorkerEvent::Accepted
                    }
                    2 => {
                        let error = crate::protocol::decode_error(reader.byte()?)
                            .map_err(|_| WorkerError::Protocol)?;
                        reader.end()?;
                        return Err(WorkerError::Script(error));
                    }
                    _ => return Err(WorkerError::Protocol),
                };
                reader.end()?;
                self.request.clear();
                self.response.clear();
                return Ok(Some(event));
            }
        }
        if Instant::now() >= self.deadline {
            Err(WorkerError::Timeout)
        } else {
            Ok(None)
        }
    }
    pub fn stop(&mut self) {
        self.retire(WorkerError::Retiring);
    }
    pub fn reject(&mut self) {
        self.retire(WorkerError::Script(ScriptError::Faulted));
    }
    fn retire(&mut self, error: WorkerError) {
        if matches!(self.state, State::Reaped) {
            return;
        }
        self.state = State::Retiring;
        self.fault.get_or_insert(error);
        self.request.clear();
        self.response.clear();
        // Kills the child's whole group; failure does not release ownership.
        self.child.kill();
        drop(self.child.take_stdin());
        drop(self.child.take_stdout());
    }
    pub fn poll_retirement(&mut self) -> Retirement {
        match self.state {
            State::Reaped => Retirement::Reaped,
            State::Retiring => match self.child.try_reap() {
                Ok(Some(_)) => {
                    self.state = State::Reaped;
                    Retirement::Reaped
                }
                Ok(None) | Err(_) => Retirement::Unconfirmed,
            },
            _ => Retirement::Running,
        }
    }
}

/// Blocking IO belongs only to the dedicated child. The host enforces the outer
/// wall deadline; each VM independently checks its init/owner-thread CPU budget.
pub fn run_text_worker_stdio() -> io::Result<()> {
    super::worker::child_containment(&super::worker::LIVE_PROFILE)?;
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut vm: Option<TextBatchVm> = None;
    loop {
        let mut header = [0; 4];
        stdin.read_exact(&mut header)?;
        let length = u32::from_le_bytes(header) as usize;
        if length == 0 || length > MAX_REQUEST {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = vec![0; length];
        stdin.read_exact(&mut bytes)?;
        let result = process(&bytes, &mut vm);
        let failed = result.is_err();
        let response = match result {
            Ok(bytes) => bytes,
            Err(error) => vec![
                2,
                crate::protocol::error_code(match error {
                    WorkerError::Script(error) => error,
                    _ => ScriptError::Engine,
                }),
            ],
        };
        stdout.write_all(&frame(response))?;
        stdout.flush()?;
        if failed {
            return Ok(());
        }
    }
}
fn process(bytes: &[u8], vm: &mut Option<TextBatchVm>) -> Result<Vec<u8>, WorkerError> {
    let mut reader = Reader(bytes);
    let result = (|| {
        match reader.byte()? {
            0 if vm.is_none() => {
                let transaction = reader.id()?;
                let clock = ClockSnapshot::new(reader.u64()?).map_err(WorkerError::Script)?;
                let count = reader.u32()?;
                if count == 0 || count > MAX_TEXT_PROGRAMS {
                    return Err(WorkerError::Protocol);
                }
                let mut programs = Vec::with_capacity(count);
                for _ in 0..count {
                    let source = reader.string(MAX_TEXT_SOURCE_BYTES, false)?;
                    let initial = reader.string(MAX_TEXT_BYTES, true)?;
                    let count = reader.u32()?;
                    if count > 32 {
                        return Err(WorkerError::Protocol);
                    }
                    let mut properties = Vec::with_capacity(count);
                    for _ in 0..count {
                        let name = reader.string(128, false)?;
                        let value = match reader.byte()? {
                            0 => TextProperty::Checkbox(false),
                            1 => TextProperty::Checkbox(true),
                            2 => TextProperty::Text(reader.string(MAX_TEXT_BYTES, true)?),
                            _ => return Err(WorkerError::Protocol),
                        };
                        properties.push((name, value));
                    }
                    programs.push(TextProgram {
                        source,
                        initial,
                        properties,
                    });
                }
                reader.end()?;
                *vm = Some(
                    TextBatchVm::prepare(&programs, transaction, clock)
                        .map_err(WorkerError::Script)?,
                );
            }
            1 => {
                let transaction = reader.id()?;
                let clock = ClockSnapshot::new(reader.u64()?).map_err(WorkerError::Script)?;
                reader.end()?;
                vm.as_mut()
                    .ok_or(WorkerError::Protocol)?
                    .tick(transaction, clock)
                    .map_err(WorkerError::Script)?;
            }
            2 => {
                let transaction = reader.id()?;
                let revision = reader.u64()?;
                reader.end()?;
                vm.as_mut()
                    .ok_or(WorkerError::Protocol)?
                    .accept(transaction, revision)
                    .map_err(WorkerError::Script)?;
                return Ok(vec![1]);
            }
            _ => return Err(WorkerError::Protocol),
        }
        let batch = vm
            .as_ref()
            .ok_or(WorkerError::Protocol)?
            .candidate()
            .map_err(WorkerError::Script)?;
        let mut response = vec![0];
        put_id(&mut response, batch.transaction);
        put_u64(&mut response, batch.clock.milliseconds());
        put_u32(&mut response, batch.values.len());
        for value in &batch.values {
            put_string(&mut response, value);
        }
        Ok(response)
    })();
    if result.is_err() {
        *vm = None;
    }
    result
}
fn put_u64(bytes: &mut Vec<u8>, value: u64) {
    bytes.extend_from_slice(&value.to_le_bytes());
}
fn put_u32(bytes: &mut Vec<u8>, value: usize) {
    bytes.extend_from_slice(&(value as u32).to_le_bytes());
}
fn put_id(bytes: &mut Vec<u8>, id: TextTransaction) {
    for value in [id.generation, id.sequence, id.base_revision] {
        put_u64(bytes, value);
    }
}
fn put_string(bytes: &mut Vec<u8>, string: &str) {
    put_u32(bytes, string.len());
    bytes.extend_from_slice(string.as_bytes());
}
fn frame(bytes: Vec<u8>) -> Vec<u8> {
    let mut frame = Vec::with_capacity(bytes.len() + 4);
    put_u32(&mut frame, bytes.len());
    frame.extend(bytes);
    frame
}
struct Reader<'a>(&'a [u8]);
impl Reader<'_> {
    fn take(&mut self, length: usize) -> Result<&[u8], WorkerError> {
        if length > self.0.len() {
            return Err(WorkerError::Protocol);
        }
        let (value, rest) = self.0.split_at(length);
        self.0 = rest;
        Ok(value)
    }
    fn byte(&mut self) -> Result<u8, WorkerError> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<usize, WorkerError> {
        Ok(u32::from_le_bytes(
            self.take(4)?
                .try_into()
                .map_err(|_| WorkerError::Protocol)?,
        ) as usize)
    }
    fn u64(&mut self) -> Result<u64, WorkerError> {
        Ok(u64::from_le_bytes(
            self.take(8)?
                .try_into()
                .map_err(|_| WorkerError::Protocol)?,
        ))
    }
    fn id(&mut self) -> Result<TextTransaction, WorkerError> {
        Ok(TextTransaction {
            generation: self.u64()?,
            sequence: self.u64()?,
            base_revision: self.u64()?,
        })
    }
    fn string(&mut self, limit: usize, no_nul: bool) -> Result<String, WorkerError> {
        let len = self.u32()?;
        if len > limit {
            return Err(WorkerError::Protocol);
        }
        let value = std::str::from_utf8(self.take(len)?).map_err(|_| WorkerError::Protocol)?;
        if no_nul && value.contains('\0') {
            return Err(WorkerError::Protocol);
        }
        Ok(value.to_owned())
    }
    fn end(&self) -> Result<(), WorkerError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(WorkerError::Protocol)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parser_rejects_truncation_trailing_bytes_lengths_and_invalid_utf8() {
        let mut value = Vec::new();
        put_string(&mut value, "hello");
        assert_eq!(Reader(&value).string(5, true).unwrap(), "hello");
        for length in 0..value.len() {
            assert!(Reader(&value[..length]).string(5, true).is_err());
        }
        assert!(Reader(&value).string(4, true).is_err());
        assert!(Reader(&[1, 0, 0, 0, 255]).string(5, true).is_err());
        assert!(Reader(&[1, 0, 0, 0, 0]).string(5, true).is_err());
        let mut vm = None;
        assert!(process(&[255], &mut vm).is_err());
        assert!(vm.is_none());
    }
    #[test]
    fn duplicate_prepare_and_bad_receipt_drop_entire_owner() {
        let mut bytes = vec![0];
        let id = TextTransaction {
            generation: 1,
            sequence: 1,
            base_revision: 0,
        };
        put_id(&mut bytes, id);
        put_u64(&mut bytes, 0);
        put_u32(&mut bytes, 1);
        put_string(&mut bytes, "export function update(v){return v}");
        put_string(&mut bytes, "A");
        // Property count; the fixture predates per-program script properties.
        put_u32(&mut bytes, 0);
        let mut vm = None;
        assert!(process(&bytes, &mut vm).is_ok());
        assert!(process(&bytes, &mut vm).is_err());
        assert!(vm.is_none());
        assert!(process(&bytes, &mut vm).is_ok());
        let mut accept = vec![2];
        put_id(&mut accept, id);
        put_u64(&mut accept, 0);
        assert!(process(&accept, &mut vm).is_err());
        assert!(vm.is_none());
        let mut trailing = bytes;
        trailing.push(0);
        assert!(process(&trailing, &mut vm).is_err());
        assert!(vm.is_none());
    }
}
