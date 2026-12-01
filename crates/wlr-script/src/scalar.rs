//! Number-valued property boundary, using the same bounded VM and child owner.
//!
//! The fixed wire value reserves three numeric lanes. Number mode uses only x;
//! the other two lanes must be zero. JavaScript receives and returns a primitive
//! Number, never a synthetic vector or a rewritten module.

use crate::{
    Assignment, ClockSnapshot, Limits, PropertyVm, ScriptError, StopHandle, TickInput,
    TransactionId, Vec3,
};

/// Finite number. The renderer's f32 conversion remains explicitly checked.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scalar(f64);
impl Scalar {
    pub fn new(value: f64) -> Result<Self, ScriptError> {
        if value.is_finite() {
            Ok(Self(value))
        } else {
            Err(ScriptError::InvalidResult)
        }
    }
    #[must_use]
    pub fn value(self) -> f64 {
        self.0
    }
    pub fn to_f32(self) -> Result<f32, ScriptError> {
        if self.0.abs() > f64::from(f32::MAX) {
            Err(ScriptError::InvalidResult)
        } else {
            Ok(self.0 as f32)
        }
    }
    fn wire(self) -> Vec3 {
        Vec3::new(self.0, 0.0, 0.0).expect("validated scalar and zero padding")
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScalarTickInput {
    pub transaction: TransactionId,
    pub value: Scalar,
    pub clock: ClockSnapshot,
}
impl ScalarTickInput {
    fn wire(self) -> TickInput {
        TickInput {
            transaction: self.transaction,
            value: self.value.wire(),
            clock: self.clock,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScalarAssignment {
    pub transaction: TransactionId,
    pub value: Scalar,
}
impl ScalarAssignment {
    fn from_wire(assignment: Assignment) -> Result<Self, ScriptError> {
        let [value, y, z] = assignment.value.components();
        if y != 0.0 || z != 0.0 {
            return Err(ScriptError::InvalidResult);
        }
        let value = Scalar::new(value)?;
        value.to_f32()?;
        Ok(Self {
            transaction: assignment.transaction,
            value,
        })
    }
}

/// Owner-local Number VM. Compilation requires an external process watchdog,
/// exactly as for `PropertyVm`. Rejection or execution failure is terminal.
#[derive(Debug)]
pub struct ScalarVm(PropertyVm);
impl ScalarVm {
    pub fn prepare(
        source: &str,
        input: ScalarTickInput,
        limits: Limits,
    ) -> Result<(Self, ScalarAssignment), ScriptError> {
        let (vm, assignment) = PropertyVm::prepare_number(source, input.wire(), limits)?;
        Ok((Self(vm), ScalarAssignment::from_wire(assignment)?))
    }
    pub fn tick(&mut self, input: ScalarTickInput) -> Result<ScalarAssignment, ScriptError> {
        ScalarAssignment::from_wire(self.0.tick(input.wire())?)
    }
    pub fn accept(&mut self, transaction: TransactionId, revision: u64) -> Result<(), ScriptError> {
        self.0.accept(transaction, revision)
    }
    pub fn reject(&mut self) {
        self.0.reject();
    }
    pub fn stop(&mut self) {
        self.0.stop();
    }
    #[must_use]
    pub fn stop_handle(&self) -> StopHandle {
        self.0.stop_handle()
    }
}

#[cfg(unix)]
mod child {
    use super::*;
    use crate::{Retirement, ScriptWorker, WorkerError, WorkerEvent};
    use std::{path::Path, time::Instant};

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum ScalarWorkerEvent {
        Assignment(ScalarAssignment),
        Accepted,
    }

    /// One supervised child with one transaction credit and the existing
    /// watchdog, bounded IPC and explicit reap contract.
    #[derive(Debug)]
    #[must_use = "retain the child owner until retirement is confirmed"]
    pub struct ScalarWorker(ScriptWorker);
    impl ScalarWorker {
        pub fn spawn(
            executable: &Path,
            source: &str,
            input: ScalarTickInput,
            limits: Limits,
        ) -> Result<Self, WorkerError> {
            ScriptWorker::spawn_number(executable, source, input.wire(), limits).map(Self)
        }
        pub fn tick(&mut self, input: ScalarTickInput) -> Result<(), WorkerError> {
            self.0.tick(input.wire())
        }
        /// The host must validate the property-specific range and commit before
        /// this receipt. ACK failure never authorizes rollback of host values.
        pub fn accept(
            &mut self,
            transaction: TransactionId,
            revision: u64,
        ) -> Result<(), WorkerError> {
            self.0.accept(transaction, revision)
        }
        pub fn poll(&mut self) -> Result<Option<ScalarWorkerEvent>, WorkerError> {
            match self.0.poll()? {
                Some(WorkerEvent::Assignment(assignment)) => {
                    match ScalarAssignment::from_wire(assignment) {
                        Ok(assignment) => Ok(Some(ScalarWorkerEvent::Assignment(assignment))),
                        Err(_) => {
                            self.0.retire(WorkerError::Protocol);
                            Err(WorkerError::Protocol)
                        }
                    }
                }
                Some(WorkerEvent::Accepted) => Ok(Some(ScalarWorkerEvent::Accepted)),
                None => Ok(None),
            }
        }
        #[must_use]
        pub fn deadline(&self) -> Option<Instant> {
            self.0.deadline()
        }
        pub fn reject(&mut self) {
            self.0.reject();
        }
        pub fn stop(&mut self) {
            self.0.stop();
        }
        pub fn poll_retirement(&mut self) -> Retirement {
            self.0.poll_retirement()
        }
    }
}
#[cfg(unix)]
pub use child::{ScalarWorker, ScalarWorkerEvent};
