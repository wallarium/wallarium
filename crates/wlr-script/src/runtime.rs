use std::{
    cell::Cell,
    fmt,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use rquickjs::{
    Atom, Context, Ctx, Exception, Filter, Function, Module, Object, Persistent, Runtime, Value,
    context::intrinsic,
    loader::{ImportAttributes, ModuleLoader, Resolver},
    module::{Declarations, Exports, ModuleDef},
    object::Property,
    promise::PromiseState,
};

use crate::{Assignment, ScriptError, TickInput, TransactionId, Vec3, hsv_to_rgb};

mod budget;
pub(crate) use budget::{Budget, BudgetClock, SystemClock};

#[cfg(test)]
mod budget_tests;

/// Candidate caps. Init uses wall time; ticks use owner-thread CPU time.
/// Cooperative limits require an external wall watchdog to terminate/reap
/// unresponsive compilation or execution.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub source_bytes: usize,
    pub heap_bytes: usize,
    pub stack_bytes: usize,
    pub init_budget: Duration,
    pub tick_budget: Duration,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            source_bytes: 4 * 1024 * 1024,
            heap_bytes: 64 * 1024 * 1024,
            stack_bytes: 256 * 1024,
            init_budget: Duration::from_millis(100),
            tick_budget: Duration::from_millis(5),
        }
    }
}
impl Limits {
    pub(crate) fn validate(self) -> Result<Self, ScriptError> {
        let max = Self::default();
        if self.source_bytes == 0
            || self.source_bytes > max.source_bytes
            || self.heap_bytes == 0
            || self.heap_bytes > max.heap_bytes
            || self.stack_bytes == 0
            || self.stack_bytes > max.stack_bytes
            || self.init_budget.is_zero()
            || self.init_budget > max.init_budget
            || self.tick_budget.is_zero()
            || self.tick_budget > max.tick_budget
        {
            return Err(ScriptError::InvalidLimits);
        }
        Ok(self)
    }
}

/// Only the stop bit is shared across threads; no QuickJS handle leaves its owner.
#[derive(Clone, Debug)]
pub struct StopHandle(Arc<AtomicBool>);
impl StopHandle {
    pub fn stop(&self) {
        self.0.store(true, Ordering::Release);
    }
    fn is_stopped(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug)]
enum State {
    Pending(Assignment),
    Ready {
        previous: TransactionId,
        revision: u64,
    },
    Faulted,
}

#[derive(Clone, Copy, Debug)]
enum ValueKind {
    Vec3,
    Number,
}

/// Owner-local runtime. Persistent roots precede context/runtime in drop order.
/// A rejected transaction faults the entire instance: the JS heap is not rolled back.
pub struct PropertyVm {
    kind: ValueKind,
    update: Option<Persistent<Function<'static>>>,
    context: Context,
    runtime: Runtime,
    clock: Rc<Cell<u64>>,
    budget: Rc<Budget>,
    stop: StopHandle,
    limits: Limits,
    state: State,
}
impl fmt::Debug for PropertyVm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PropertyVm")
            .field("limits", &self.limits)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl PropertyVm {
    /// Compiles one true ES module and invokes update exactly once. Must be
    /// called inside a process supervised by the host, never on the frame thread.
    pub fn prepare(
        source: &str,
        input: TickInput,
        limits: Limits,
    ) -> Result<(Self, Assignment), ScriptError> {
        Self::prepare_with_clock(source, input, limits, Rc::new(SystemClock))
    }

    fn prepare_with_clock(
        source: &str,
        input: TickInput,
        limits: Limits,
        budget_clock: Rc<dyn BudgetClock>,
    ) -> Result<(Self, Assignment), ScriptError> {
        Self::prepare_with_kind(source, input, limits, budget_clock, ValueKind::Vec3)
    }

    pub(crate) fn prepare_number(
        source: &str,
        input: TickInput,
        limits: Limits,
    ) -> Result<(Self, Assignment), ScriptError> {
        Self::prepare_with_kind(
            source,
            input,
            limits,
            Rc::new(SystemClock),
            ValueKind::Number,
        )
    }

    fn prepare_with_kind(
        source: &str,
        input: TickInput,
        limits: Limits,
        budget_clock: Rc<dyn BudgetClock>,
        kind: ValueKind,
    ) -> Result<(Self, Assignment), ScriptError> {
        let limits = limits.validate()?;
        if source.len() > limits.source_bytes {
            return Err(ScriptError::SourceLimit);
        }
        let budget = Rc::new(Budget::initial(limits.init_budget, budget_clock)?);
        let runtime = Runtime::new().map_err(engine_error)?;
        runtime.set_memory_limit(limits.heap_bytes);
        runtime.set_max_stack_size(limits.stack_bytes);
        runtime.set_loader(
            ColorResolver,
            ModuleLoader::default().with_module("WEColor", ColorModule),
        );
        let stop = StopHandle(Arc::new(AtomicBool::new(false)));
        // Shared ownership is owner-local: callback checks the same active budget.
        let interrupt_budget = Rc::clone(&budget);
        let interrupt_stop = stop.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            interrupt_stop.is_stopped() || interrupt_budget.check().is_err()
        })));
        let context = Context::custom::<(intrinsic::Eval, intrinsic::Promise)>(&runtime)
            .map_err(engine_error)?;
        let clock = Rc::new(Cell::new(input.clock.milliseconds()));
        let now = Rc::clone(&clock);
        let update = context.with(|ctx| -> Result<_, ScriptError> {
            ctx.globals()
                .set(
                    "__script_now",
                    Function::new(ctx.clone(), move || now.get() as f64).map_err(engine_error)?,
                )
                .map_err(engine_error)?;
            ctx.eval::<(), _>(BOOTSTRAP).map_err(engine_error)?;
            let module = Module::declare(ctx.clone(), "property", source.as_bytes())
                .map_err(engine_error)?;
            let (module, evaluation) = module.eval().map_err(engine_error)?;
            match evaluation.state() {
                PromiseState::Pending => return Err(ScriptError::UnsupportedAsync),
                PromiseState::Rejected => return Err(ScriptError::Engine),
                PromiseState::Resolved => {}
            }
            let update: Function = module.get("update").map_err(engine_error)?;
            Ok(Persistent::save(&ctx, update))
        });
        let mut vm = Self {
            kind,
            update: None,
            context,
            runtime,
            clock,
            budget,
            stop,
            limits,
            state: State::Faulted,
        };
        vm.update = Some(vm.finish_operation(update)?);
        let value = vm.call(input.value)?;
        let assignment = Assignment {
            transaction: input.transaction,
            value,
        };
        vm.state = State::Pending(assignment);
        Ok((vm, assignment))
    }

    #[must_use]
    pub fn stop_handle(&self) -> StopHandle {
        self.stop.clone()
    }

    /// A matching receipt is required before another tick is admitted.
    pub fn accept(
        &mut self,
        transaction: TransactionId,
        committed_revision: u64,
    ) -> Result<(), ScriptError> {
        self.ensure_running()?;
        let State::Pending(batch) = self.state else {
            return self.fault(ScriptError::StaleTransaction);
        };
        if batch.transaction != transaction || committed_revision <= transaction.base_revision {
            return self.fault(ScriptError::StaleTransaction);
        }
        self.state = State::Ready {
            previous: transaction,
            revision: committed_revision,
        };
        Ok(())
    }

    /// Rejection is terminal even when the previous JS call already mutated closures.
    pub fn reject(&mut self) {
        self.state = State::Faulted;
    }

    pub fn tick(&mut self, input: TickInput) -> Result<Assignment, ScriptError> {
        self.ensure_running()?;
        let State::Ready { previous, revision } = self.state else {
            return Err(ScriptError::Busy);
        };
        if input.transaction.generation != previous.generation
            || input.transaction.property != previous.property
            || previous.sequence.checked_add(1) != Some(input.transaction.sequence)
            || input.transaction.base_revision != revision
        {
            return self.fault(ScriptError::StaleTransaction);
        }
        self.clock.set(input.clock.milliseconds());
        if let Err(error) = self.budget.begin_tick(self.limits.tick_budget) {
            return self.fault(error);
        }
        let value = self.call(input.value)?;
        let assignment = Assignment {
            transaction: input.transaction,
            value,
        };
        self.state = State::Pending(assignment);
        Ok(assignment)
    }

    pub fn stop(&mut self) {
        self.stop.stop();
        self.state = State::Faulted;
        self.update = None;
    }

    fn ensure_running(&self) -> Result<(), ScriptError> {
        if self.stop.is_stopped() {
            Err(ScriptError::Stopped)
        } else if matches!(self.state, State::Faulted) {
            Err(ScriptError::Faulted)
        } else {
            Ok(())
        }
    }

    fn fault<T>(&mut self, error: ScriptError) -> Result<T, ScriptError> {
        self.state = State::Faulted;
        Err(error)
    }

    fn call(&mut self, input: Vec3) -> Result<Vec3, ScriptError> {
        let result = self.context.with(|ctx| {
            // Clone increments the owner-local JS root; the stored root remains for future ticks.
            let update = self
                .update
                .as_ref()
                .ok_or(ScriptError::Faulted)?
                .clone()
                .restore(&ctx)
                .map_err(engine_error)?;
            let result: Value = match self.kind {
                ValueKind::Vec3 => {
                    let value = write_vec3(&ctx, input).map_err(engine_error)?;
                    update.call((value,)).map_err(engine_error)?
                }
                ValueKind::Number => {
                    let [value, y, z] = input.components();
                    if y != 0.0 || z != 0.0 {
                        return Err(ScriptError::InvalidResult);
                    }
                    update.call((value,)).map_err(engine_error)?
                }
            };
            let value = match self.kind {
                ValueKind::Vec3 => read_vec3(result)?,
                ValueKind::Number => {
                    if result.is_promise() {
                        return Err(ScriptError::UnsupportedAsync);
                    }
                    Vec3::new(
                        result.as_number().ok_or(ScriptError::InvalidResult)?,
                        0.0,
                        0.0,
                    )?
                }
            };
            value.to_f32()?;
            Ok(value)
        });
        let result = self.finish_operation(result);
        if result.is_err() {
            self.state = State::Faulted;
        }
        result
    }

    fn finish_operation<T>(&self, result: Result<T, ScriptError>) -> Result<T, ScriptError> {
        if self.stop.is_stopped() {
            return Err(ScriptError::Stopped);
        }
        self.budget.check()?;
        if self.runtime.is_job_pending() {
            return Err(ScriptError::UnsupportedAsync);
        }
        result
    }
}

fn engine_error(error: rquickjs::Error) -> ScriptError {
    if matches!(error, rquickjs::Error::Allocation) {
        ScriptError::MemoryLimit
    } else {
        ScriptError::Engine
    }
}

fn write_vec3<'js>(ctx: &Ctx<'js>, value: Vec3) -> rquickjs::Result<Object<'js>> {
    let object = Object::new(ctx.clone())?;
    for (key, number) in ["x", "y", "z"].into_iter().zip(value.components()) {
        object.prop(
            key,
            Property::from(number)
                .writable()
                .enumerable()
                .configurable(),
        )?;
    }
    Ok(object)
}

fn read_vec3(value: Value<'_>) -> Result<Vec3, ScriptError> {
    if value.is_promise() {
        return Err(ScriptError::UnsupportedAsync);
    }
    if value.is_array() || value.is_function() {
        return Err(ScriptError::InvalidResult);
    }
    let ctx = value.ctx().clone();
    let object = value.into_object().ok_or(ScriptError::InvalidResult)?;
    let prototype = object.get_prototype();
    if prototype.is_some()
        && prototype
            != Object::new(ctx.clone())
                .map_err(engine_error)?
                .get_prototype()
    {
        return Err(ScriptError::InvalidResult);
    }
    let expected = [
        Atom::from_str(ctx.clone(), "x").map_err(engine_error)?,
        Atom::from_str(ctx.clone(), "y").map_err(engine_error)?,
        Atom::from_str(ctx, "z").map_err(engine_error)?,
    ];
    let mut seen = 0_u8;
    // No hostile key strings are copied into Rust. Exact shape also rejects
    // cyclic objects with extra edges; only fixed numeric components cross out.
    for key in object.own_keys::<Atom>(Filter::new().string().symbol()) {
        let key = key.map_err(engine_error)?;
        let Some(index) = expected.iter().position(|expected| *expected == key) else {
            return Err(ScriptError::InvalidResult);
        };
        seen |= 1 << index;
    }
    if seen != 0b111 {
        return Err(ScriptError::InvalidResult);
    }
    let component = |key: &str| -> Result<f64, ScriptError> {
        let value: Value = object.get(key).map_err(engine_error)?;
        value.as_number().ok_or(ScriptError::InvalidResult)
    };
    Vec3::new(component("x")?, component("y")?, component("z")?)
}

struct ColorResolver;
impl Resolver for ColorResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        _base: &str,
        name: &str,
        attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        if name == "WEColor" && attributes.is_none() {
            Ok("WEColor".to_owned())
        } else {
            Err(rquickjs::Error::new_resolving("property", "unavailable"))
        }
    }
}
struct ColorModule;
impl ModuleDef for ColorModule {
    fn declare<'js>(decl: &Declarations<'js>) -> rquickjs::Result<()> {
        decl.declare("hsv2rgb")?;
        Ok(())
    }
    fn evaluate<'js>(ctx: &Ctx<'js>, exports: &Exports<'js>) -> rquickjs::Result<()> {
        exports.export(
            "hsv2rgb",
            Function::new(ctx.clone(), |ctx: Ctx<'js>, value: Value<'js>| {
                let rgb = read_vec3(value)
                    .and_then(hsv_to_rgb)
                    .map_err(|_| Exception::throw_type(&ctx, "invalid HSV Vec3"))?;
                write_vec3(&ctx, rgb)
            })?,
        )?;
        Ok(())
    }
}

const BOOTSTRAP: &str = r#"
(() => {
  const now = globalThis.__script_now;
  delete globalThis.__script_now;
  const denied = () => { throw new TypeError('capability unavailable'); };
  Object.defineProperty(globalThis, 'Date', {
    value: Object.freeze({now}), writable: false, configurable: false
  });
  Object.defineProperty(Math, 'random', {value: denied, writable: false, configurable: false});
  for (const fn of [function(){}, function*(){}, async function(){}, async function*(){}]) {
    Object.defineProperty(Object.getPrototypeOf(fn), 'constructor', {
      value: denied, writable: false, configurable: false
    });
  }
  Object.defineProperty(globalThis, 'eval', {value: denied, writable: false, configurable: false});
  Object.defineProperty(globalThis, 'Function', {value: denied, writable: false, configurable: false});
})();
"#;

pub(crate) mod text;
