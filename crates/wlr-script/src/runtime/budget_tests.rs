use super::*;
use crate::{ClockSnapshot, PropertyId};
use std::time::Instant;

struct ControlledClock {
    wall: Cell<Instant>,
    cpu: Cell<Result<Duration, ScriptError>>,
    cpu_reads: Cell<usize>,
}

impl ControlledClock {
    fn new() -> Self {
        Self {
            wall: Cell::new(Instant::now()),
            cpu: Cell::new(Ok(Duration::from_secs(1))),
            cpu_reads: Cell::new(0),
        }
    }
}

impl BudgetClock for ControlledClock {
    fn wall_now(&self) -> Instant {
        self.wall.get()
    }

    fn thread_cpu_now(&self) -> Result<Duration, ScriptError> {
        self.cpu_reads.set(self.cpu_reads.get() + 1);
        self.cpu.get()
    }
}

fn input(sequence: u64) -> TickInput {
    TickInput {
        transaction: TransactionId {
            generation: 1,
            sequence,
            base_revision: sequence,
            property: PropertyId {
                object: 2,
                effect: 3,
                pass: 4,
            },
        },
        value: Vec3::new(0.25, 0.5, 0.75).unwrap(),
        clock: ClockSnapshot::new(sequence * 16).unwrap(),
    }
}

fn ready(source: &str, clock: Rc<ControlledClock>) -> PropertyVm {
    let (mut vm, batch) =
        PropertyVm::prepare_with_clock(source, input(0), Limits::default(), clock).unwrap();
    vm.accept(batch.transaction, 1).unwrap();
    vm
}

fn on_tick(vm: &PropertyVm, action: impl Fn() + 'static) {
    vm.context.with(|ctx| {
        ctx.globals()
            .set("__test_tick", Function::new(ctx.clone(), action).unwrap())
            .unwrap();
    });
}

const HOOK: &str = "let n=0; export function update(v){if(n++ > 0)__test_tick(); return v;}";

#[test]
fn tick_deschedule_and_late_finish_do_not_charge_wall_time() {
    let clock = Rc::new(ControlledClock::new());
    let mut vm = ready(HOOK, Rc::clone(&clock));
    on_tick(&vm, move || {
        clock.wall.set(clock.wall.get() + Duration::from_secs(60));
        // CPU remains constant: represents descheduling before the final check.
    });
    let batch = vm.tick(input(1)).unwrap();
    assert_eq!(batch.value, input(1).value);
    vm.accept(batch.transaction, 2).unwrap();
    assert_eq!(vm.tick(input(2)).unwrap().value, input(2).value);
}

#[test]
fn interrupt_does_not_charge_wall_jump_with_constant_cpu() {
    let clock = Rc::new(ControlledClock::new());
    let mut vm = ready(
        "let n=0; export function update(v){if(n++ === 0)return v; __test_tick(); let x=0; for(let i=0;i<100000;i++)x+=i; return v;}",
        Rc::clone(&clock),
    );
    let advance = Rc::clone(&clock);
    on_tick(&vm, move || {
        advance
            .wall
            .set(advance.wall.get() + Duration::from_secs(60));
    });
    assert_eq!(vm.tick(input(1)).unwrap().value, input(1).value);
    assert!(
        clock.cpu_reads.get() > 2,
        "loop must exercise the interrupt clock as well as admission/final checks"
    );
}

#[test]
fn tick_cpu_boundary_is_enforced_after_short_js_return() {
    for elapsed in [Duration::from_micros(4999), Duration::from_millis(5)] {
        let clock = Rc::new(ControlledClock::new());
        let mut vm = ready(HOOK, Rc::clone(&clock));
        on_tick(&vm, move || {
            clock.cpu.set(Ok(Duration::from_secs(1) + elapsed));
        });
        let result = vm.tick(input(1));
        if elapsed < Duration::from_millis(5) {
            assert_eq!(result.unwrap().value, input(1).value);
        } else {
            assert_eq!(result, Err(ScriptError::BudgetExceeded));
            assert_eq!(vm.tick(input(2)), Err(ScriptError::Faulted));
        }
    }
}

#[test]
fn interrupt_charges_cpu_and_preserves_clock_failure() {
    for failure in [false, true] {
        let clock = Rc::new(ControlledClock::new());
        let mut vm = ready(
            "let n=0; export function update(v){if(n++ === 0)return v; __test_tick(); while(true){}}",
            Rc::clone(&clock),
        );
        on_tick(&vm, move || {
            clock.cpu.set(if failure {
                Err(ScriptError::BudgetClockUnavailable)
            } else {
                Ok(Duration::from_millis(1005))
            });
        });
        assert_eq!(
            vm.tick(input(1)),
            Err(if failure {
                ScriptError::BudgetClockUnavailable
            } else {
                ScriptError::BudgetExceeded
            }),
        );
        assert_eq!(vm.tick(input(2)), Err(ScriptError::Faulted));
    }
}

#[test]
fn clock_failure_refuses_admission_and_never_falls_back_to_wall() {
    let clock = Rc::new(ControlledClock::new());
    let mut vm = ready(HOOK, Rc::clone(&clock));
    let invoked = Rc::new(Cell::new(false));
    let flag = Rc::clone(&invoked);
    on_tick(&vm, move || flag.set(true));
    clock.cpu.set(Err(ScriptError::BudgetClockUnavailable));
    assert_eq!(vm.tick(input(1)), Err(ScriptError::BudgetClockUnavailable));
    assert!(!invoked.get(), "failed CPU clock must refuse JS admission");
    clock.cpu.set(Ok(Duration::from_secs(1)));
    assert_eq!(vm.tick(input(1)), Err(ScriptError::Faulted));
}

#[test]
fn finish_refuses_clock_failure_and_backwards_cpu_reading() {
    for reading in [
        Err(ScriptError::BudgetClockUnavailable),
        Ok(Duration::from_millis(999)),
    ] {
        let clock = Rc::new(ControlledClock::new());
        let mut vm = ready(HOOK, Rc::clone(&clock));
        on_tick(&vm, move || clock.cpu.set(reading));
        assert_eq!(vm.tick(input(1)), Err(ScriptError::BudgetClockUnavailable));
        assert_eq!(vm.tick(input(2)), Err(ScriptError::Faulted));
    }
}

#[test]
fn backwards_cpu_between_ticks_is_terminal() {
    let clock = Rc::new(ControlledClock::new());
    let mut vm = ready("export function update(v){return v}", Rc::clone(&clock));
    let batch = vm.tick(input(1)).unwrap();
    vm.accept(batch.transaction, 2).unwrap();
    clock.cpu.set(Ok(Duration::from_millis(999)));
    assert_eq!(vm.tick(input(2)), Err(ScriptError::BudgetClockUnavailable));
}

#[test]
fn initialization_keeps_100ms_wall_budget_even_without_cpu_clock() {
    let clock = Rc::new(ControlledClock::new());
    clock.cpu.set(Err(ScriptError::BudgetClockUnavailable));
    let budget = Budget::initial(Limits::default().init_budget, clock.clone()).unwrap();
    clock.wall.set(clock.wall.get() + Duration::from_millis(99));
    assert_eq!(budget.check(), Ok(()));
    clock.wall.set(clock.wall.get() + Duration::from_millis(1));
    assert_eq!(budget.check(), Err(ScriptError::BudgetExceeded));
}

#[test]
#[cfg(target_os = "linux")]
fn normal_system_cpu_clock_tick_preserves_assignment_and_ack() {
    let (mut vm, batch) = PropertyVm::prepare(
        "export function update(v){return {x:v.x + 0.125,y:v.y,z:v.z}}",
        input(0),
        Limits::default(),
    )
    .unwrap();
    vm.accept(batch.transaction, 1).unwrap();
    let next = vm.tick(input(1)).unwrap();
    assert_eq!(next.value, Vec3::new(0.375, 0.5, 0.75).unwrap());
    assert_eq!(next.transaction, input(1).transaction);
    vm.accept(next.transaction, 2).unwrap();
}
