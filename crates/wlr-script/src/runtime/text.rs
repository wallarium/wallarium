//! Bounded primitive-string modules with one atomic batch receipt.
use std::{cell::Cell, rc::Rc};

use rquickjs::{
    Context, Function, Module, Persistent, Runtime, Value, context::intrinsic,
    promise::PromiseState,
};

use super::{Budget, BudgetClock, Limits, SystemClock, engine_error};
use crate::{ClockSnapshot, ScriptError};

pub const MAX_TEXT_BYTES: usize = 4096;
pub const MAX_TEXT_PROGRAMS: usize = 8;
pub const MAX_TEXT_SOURCE_BYTES: usize = 64 * 1024;

/// A batch identity is independent of authored layer coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextTransaction {
    pub generation: u64,
    pub sequence: u64,
    pub base_revision: u64,
}

/// Supported finite configuration supplied before authored module evaluation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextProperty {
    Checkbox(bool),
    Text(String),
}

/// Owned, unchanged ES module, initial string and resolved configuration.
pub struct TextProgram {
    pub source: String,
    pub initial: String,
    pub properties: Vec<(String, TextProperty)>,
}
impl std::fmt::Debug for TextProgram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextProgram")
            .field("source_bytes", &self.source.len())
            .field("initial_bytes", &self.initial.len())
            .finish()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct TextBatch {
    pub transaction: TextTransaction,
    pub clock: ClockSnapshot,
    pub values: Vec<String>,
}

enum State {
    Pending(TextBatch),
    Ready {
        previous: TextTransaction,
        revision: u64,
    },
    Faulted,
}

/// A batch never partially advances its committed input strings. JS closure state
/// is not rolled back: any failure or rejected candidate faults every module.
/// Untrusted preparation must execute in a supervised child, not on a frame thread.
pub struct TextBatchVm {
    modules: Vec<TextVm>,
    values: Vec<String>,
    state: State,
    budget: Rc<Budget>,
}
impl std::fmt::Debug for TextBatchVm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextBatchVm")
            .field("modules", &self.modules.len())
            .finish_non_exhaustive()
    }
}
impl TextBatchVm {
    pub fn prepare(
        programs: &[TextProgram],
        transaction: TextTransaction,
        clock: ClockSnapshot,
    ) -> Result<Self, ScriptError> {
        Self::prepare_with_clock(programs, transaction, clock, Rc::new(SystemClock))
    }
    fn prepare_with_clock(
        programs: &[TextProgram],
        transaction: TextTransaction,
        clock: ClockSnapshot,
        budget_clock: Rc<dyn BudgetClock>,
    ) -> Result<Self, ScriptError> {
        if programs.is_empty()
            || programs.len() > MAX_TEXT_PROGRAMS
            || transaction.generation == 0
            || transaction.sequence != 1
            || transaction.base_revision != 0
        {
            return Err(ScriptError::InvalidLimits);
        }
        for program in programs {
            if program.source.is_empty() || program.source.len() > MAX_TEXT_SOURCE_BYTES {
                return Err(ScriptError::SourceLimit);
            }
            check_text(&program.initial)?;
        }
        let budget = Rc::new(Budget::initial(
            Limits::default().init_budget,
            budget_clock,
        )?);
        let mut modules = Vec::with_capacity(programs.len());
        let mut values = Vec::with_capacity(programs.len());
        for program in programs {
            let (module, initial) = TextVm::prepare(program, clock, Rc::clone(&budget))?;
            modules.push(module);
            values.push(initial);
        }
        let mut vm = Self {
            modules,
            values,
            state: State::Faulted,
            budget,
        };
        vm.evaluate(transaction, clock)?;
        Ok(vm)
    }
    pub fn candidate(&self) -> Result<&TextBatch, ScriptError> {
        match &self.state {
            State::Pending(batch) => Ok(batch),
            State::Ready { .. } => Err(ScriptError::Busy),
            State::Faulted => Err(ScriptError::Faulted),
        }
    }
    pub fn accept(
        &mut self,
        transaction: TextTransaction,
        revision: u64,
    ) -> Result<(), ScriptError> {
        let old = std::mem::replace(&mut self.state, State::Faulted);
        let State::Pending(batch) = old else {
            return Err(ScriptError::StaleTransaction);
        };
        if batch.transaction != transaction || revision <= transaction.base_revision {
            return Err(ScriptError::StaleTransaction);
        }
        self.values = batch.values;
        self.state = State::Ready {
            previous: transaction,
            revision,
        };
        Ok(())
    }
    pub fn tick(
        &mut self,
        transaction: TextTransaction,
        clock: ClockSnapshot,
    ) -> Result<(), ScriptError> {
        let State::Ready { previous, revision } = self.state else {
            return Err(if matches!(self.state, State::Faulted) {
                ScriptError::Faulted
            } else {
                ScriptError::Busy
            });
        };
        if previous.generation != transaction.generation
            || previous.sequence.checked_add(1) != Some(transaction.sequence)
            || revision != transaction.base_revision
        {
            self.reject();
            return Err(ScriptError::StaleTransaction);
        }
        self.state = State::Faulted;
        self.evaluate(transaction, clock)
    }
    pub fn reject(&mut self) {
        self.state = State::Faulted;
    }
    fn evaluate(
        &mut self,
        transaction: TextTransaction,
        clock: ClockSnapshot,
    ) -> Result<(), ScriptError> {
        // Each operation is checked and all results are retained privately until
        // every module succeeds. The shared snapshot is set before any update.
        self.budget.begin_tick(Limits::default().tick_budget)?;
        for module in &self.modules {
            module.clock.set(clock.milliseconds());
        }
        let mut values = Vec::with_capacity(self.modules.len());
        for (module, value) in self.modules.iter_mut().zip(&self.values) {
            values.push(module.update(value)?);
        }
        self.state = State::Pending(TextBatch {
            transaction,
            clock,
            values,
        });
        Ok(())
    }
}

struct TextVm {
    update: Persistent<Function<'static>>,
    validate: Persistent<Function<'static>>,
    context: Context,
    runtime: Runtime,
    clock: Rc<Cell<u64>>,
    budget: Rc<Budget>,
}
impl TextVm {
    fn prepare(
        program: &TextProgram,
        clock: ClockSnapshot,
        budget: Rc<Budget>,
    ) -> Result<(Self, String), ScriptError> {
        validate_properties(&program.properties)?;
        let limits = Limits::default();
        let runtime = Runtime::new().map_err(engine_error)?;
        runtime.set_memory_limit(limits.heap_bytes / MAX_TEXT_PROGRAMS);
        runtime.set_max_stack_size(limits.stack_bytes);
        let interrupt = Rc::clone(&budget);
        runtime.set_interrupt_handler(Some(Box::new(move || interrupt.check().is_err())));
        let context =
            Context::custom::<(intrinsic::Eval, intrinsic::Promise, intrinsic::Date)>(&runtime)
                .map_err(engine_error)?;
        let clock = Rc::new(Cell::new(clock.milliseconds()));
        let now = Rc::clone(&clock);
        let result = context.with(|ctx| {
            ctx.globals()
                .set(
                    "__script_now",
                    Function::new(ctx.clone(), move || now.get() as f64).map_err(engine_error)?,
                )
                .map_err(engine_error)?;
            let overrides: rquickjs::Object =
                ctx.eval("Object.create(null)").map_err(engine_error)?;
            for (name, property) in &program.properties {
                match property {
                    TextProperty::Checkbox(value) => overrides.set(name.as_str(), *value),
                    TextProperty::Text(value) => overrides.set(name.as_str(), value.as_str()),
                }
                .map_err(engine_error)?;
            }
            ctx.globals()
                .set("__script_properties", overrides)
                .map_err(engine_error)?;
            let properties_complete: Function = ctx.eval(BOOTSTRAP).map_err(engine_error)?;
            let validate: Function = ctx
                .eval(
                    r#"(() => {
                const code = String.prototype.charCodeAt.call.bind(String.prototype.charCodeAt);
                return value => {
                  if (typeof value !== 'string' || value.length > 4096) return undefined;
                  for (let i=0; i<value.length; ++i) {
                    const unit=code(value,i);
                    if (unit>=0xd800 && unit<=0xdbff) {
                      const next=code(value,++i);
                      if (!(next>=0xdc00 && next<=0xdfff)) return undefined;
                    } else if (unit>=0xdc00 && unit<=0xdfff) return undefined;
                  }
                  return value;
                };
            })()"#,
                )
                .map_err(engine_error)?;
            let module = Module::declare(ctx.clone(), "text-property", program.source.as_bytes())
                .map_err(engine_error)?;
            let (module, evaluation) = module.eval().map_err(engine_error)?;
            match evaluation.state() {
                PromiseState::Pending => return Err(ScriptError::UnsupportedAsync),
                PromiseState::Rejected => return Err(ScriptError::Engine),
                PromiseState::Resolved => {}
            }
            properties_complete
                .call::<_, ()>(())
                .map_err(engine_error)?;
            let namespace = module.namespace().map_err(engine_error)?;
            let init: Value = namespace.get("init").map_err(engine_error)?;
            let initial = if init.is_undefined() {
                program.initial.clone()
            } else {
                let init = init.into_function().ok_or(ScriptError::InvalidResult)?;
                read_text(
                    init.call::<_, Value>((program.initial.as_str(),))
                        .map_err(engine_error)?,
                    &validate,
                )?
            };
            let update: Function = namespace.get("update").map_err(engine_error)?;
            Ok((
                Persistent::save(&ctx, update),
                Persistent::save(&ctx, validate),
                initial,
            ))
        });
        budget.check()?;
        if runtime.is_job_pending() {
            return Err(ScriptError::UnsupportedAsync);
        }
        let (update, validate, initial) = result?;
        Ok((
            Self {
                update,
                validate,
                context,
                runtime,
                clock,
                budget,
            },
            initial,
        ))
    }
    fn update(&mut self, value: &str) -> Result<String, ScriptError> {
        let result = self.context.with(|ctx| {
            // Root clone retains the callable across this owner-local invocation.
            let update = self.update.clone().restore(&ctx).map_err(engine_error)?;
            let validate = self.validate.clone().restore(&ctx).map_err(engine_error)?;
            read_text(
                update.call::<_, Value>((value,)).map_err(engine_error)?,
                &validate,
            )
        });
        self.budget.check()?;
        if self.runtime.is_job_pending() {
            return Err(ScriptError::UnsupportedAsync);
        }
        result
    }
}
pub(crate) fn validate_properties(
    properties: &[(String, TextProperty)],
) -> Result<(), ScriptError> {
    let mut bytes = 0usize;
    let mut names = std::collections::BTreeSet::new();
    if properties.len() > 32 {
        return Err(ScriptError::InvalidResult);
    }
    for (name, value) in properties {
        if name.is_empty() || name.len() > 128 || name.contains('\0') || !names.insert(name) {
            return Err(ScriptError::InvalidResult);
        }
        bytes += name.len();
        if let TextProperty::Text(text) = value {
            check_text(text)?;
            bytes += text.len();
        }
    }
    if bytes > 8192 {
        return Err(ScriptError::InvalidResult);
    }
    Ok(())
}

fn check_text(value: &str) -> Result<(), ScriptError> {
    if value.len() > MAX_TEXT_BYTES || value.contains('\0') {
        Err(ScriptError::InvalidResult)
    } else {
        Ok(())
    }
}
fn read_text<'js>(value: Value<'js>, validate: &Function<'js>) -> Result<String, ScriptError> {
    if value.is_promise() {
        return Err(ScriptError::UnsupportedAsync);
    }
    // Trusted primitive/UTF-16 length validation caps the subsequent strict UTF-8
    // conversion allocation at12KiB, before the final4096-byte check.
    let value: Value = validate.call((value,)).map_err(engine_error)?;
    let string = value.into_string().ok_or(ScriptError::InvalidResult)?;
    let string = string.to_string().map_err(engine_error)?;
    check_text(&string)?;
    Ok(string)
}

const BOOTSTRAP: &str = r#"
(() => {
  const overrides = globalThis.__script_properties;
  const own = Object.hasOwn, keys = Object.keys, freeze = Object.freeze, create = Object.create;
  let started = false, complete = false;
  delete globalThis.__script_properties;
  Object.defineProperty(globalThis, 'createScriptProperties', {value: () => {
    if (started) throw new TypeError('duplicate property schema');
    started = true;
    const values = create(null), used = create(null);
    let finished = false;
    const builder = create(null);
    const add = (definition, kind) => {
      if (finished || !definition || typeof definition.name !== 'string'
          || own(used, definition.name) || keys(used).length >= 32) throw new TypeError('property schema');
      const name = definition.name;
      const value = own(overrides, name) ? overrides[name] : definition.value;
      if (typeof value !== kind || (kind === 'string' && value.length > 4096)) throw new TypeError('property type');
      used[name] = true; values[name] = value; return builder;
    };
    builder.addCheckbox = definition => add(definition, 'boolean');
    builder.addText = definition => add(definition, 'string');
    builder.finish = () => {
      if (finished) throw new TypeError('property schema');
      const names = keys(overrides);
      for (let i=0; i<names.length; ++i) if (!own(used, names[i])) throw new TypeError('property schema');
      finished = true; complete = true; return freeze(values);
    };
    return freeze(builder);
  }, writable:false, configurable:false});
  const now = globalThis.__script_now;
  delete globalThis.__script_now;
  const NativeDate = globalThis.Date;
  function SnapshotDate(...args) {
    const value = new NativeDate(...(args.length ? args : [now()]));
    return new.target ? value : value.toString();
  }
  SnapshotDate.prototype = NativeDate.prototype;
  Object.defineProperties(SnapshotDate, {
    now: {value:now}, parse: {value:NativeDate.parse}, UTC: {value:NativeDate.UTC}
  });
  // Do not leave an alternate native wall-clock constructor through the
  // inherited Date prototype's constructor property.
  Object.defineProperty(NativeDate.prototype, 'constructor', {value: SnapshotDate, writable:false, configurable:false});
  Object.freeze(SnapshotDate.prototype);
  Object.freeze(SnapshotDate);
  Object.defineProperty(globalThis, 'Date', {value:SnapshotDate, writable:false, configurable:false});
  const denied = () => { throw new TypeError('capability unavailable'); };
  Object.defineProperty(Math, 'random', {value:denied, writable:false, configurable:false});
  for (const fn of [function(){}, function*(){}, async function(){}, async function*(){}]) {
    Object.defineProperty(Object.getPrototypeOf(fn), 'constructor', {value:denied, writable:false, configurable:false});
  }
  Object.defineProperty(globalThis, 'eval', {value:denied, writable:false, configurable:false});
  Object.defineProperty(globalThis, 'Function', {value:denied, writable:false, configurable:false});
  return () => { if ((started || keys(overrides).length) && !complete) throw new TypeError('unfinished property schema'); };
})();
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    struct AdvancingClock {
        cpu: Cell<Duration>,
    }
    impl BudgetClock for AdvancingClock {
        fn wall_now(&self) -> Instant {
            Instant::now()
        }
        fn thread_cpu_now(&self) -> Result<Duration, ScriptError> {
            let now = self.cpu.get();
            self.cpu.set(now + Duration::from_millis(2));
            Ok(now)
        }
    }
    #[test]
    fn aggregate_tick_budget_does_not_reset_between_modules() {
        let programs: Vec<_> = (0..3)
            .map(|_| TextProgram {
                properties: Vec::new(),
                source: "export function update(v){return v}".into(),
                initial: "A".into(),
            })
            .collect();
        let clock = Rc::new(AdvancingClock {
            cpu: Cell::new(Duration::ZERO),
        });
        let result = TextBatchVm::prepare_with_clock(
            &programs,
            TextTransaction {
                generation: 1,
                sequence: 1,
                base_revision: 0,
            },
            ClockSnapshot::new(0).unwrap(),
            clock,
        );
        assert!(matches!(result, Err(ScriptError::BudgetExceeded)));
    }
}
