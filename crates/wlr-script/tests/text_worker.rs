#![cfg(unix)]
use std::{
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use wlr_script::{
    ClockSnapshot, Retirement, TextProgram, TextTransaction, TextWorker, TextWorkerEvent,
};
fn id(sequence: u64) -> TextTransaction {
    TextTransaction {
        generation: 9,
        sequence,
        base_revision: sequence - 1,
    }
}
fn poll(worker: &mut TextWorker) -> TextWorkerEvent {
    loop {
        match worker.poll() {
            Ok(Some(event)) => return event,
            Ok(None) => thread::sleep(Duration::from_millis(1)),
            Err(e) => {
                retire(worker);
                panic!("worker failed: {e}");
            }
        }
    }
}
fn retire(worker: &mut TextWorker) {
    worker.stop();
    let until = Instant::now() + Duration::from_secs(2);
    while worker.poll_retirement() != Retirement::Reaped {
        assert!(Instant::now() < until, "unconfirmed child cleanup");
        thread::sleep(Duration::from_millis(1));
    }
}
#[test]
#[ignore = "requires ENV-bound WLR_SCRIPT_WORKER_BIN ELF, CPU only, bounded outer runner"]
fn actual_text_child_batch_credit_clock_init_and_terminal_fault() {
    let path = PathBuf::from(
        std::env::var_os("WLR_SCRIPT_WORKER_BIN").expect("ENV supplies the wlr-script-worker ELF"),
    );
    let programs = [TextProgram { properties: vec![("enabled".into(), wlr_script::TextProperty::Checkbox(true)), ("delimiter".into(), wlr_script::TextProperty::Text(":".into()))], source:"const p=createScriptProperties().addCheckbox({name:'enabled',value:false}).addText({name:'delimiter',value:'|'}).finish();export function update(v){if(!p.enabled)throw Error('override missing');return v+p.delimiter+Date.now()}".into(), initial:"A".into() }, TextProgram { properties: Vec::new(), source:"let n=0,p;export function init(v){p=v;return v}export function update(v){if(++n>2)throw Error('private');return p+':'+n+':'+new Date().getTime()}".into(), initial:"B".into() }];
    let mut worker =
        TextWorker::spawn(&path, &programs, id(1), ClockSnapshot::new(123).unwrap()).unwrap();
    let TextWorkerEvent::Candidate(first) = poll(&mut worker) else {
        panic!("candidate expected")
    };
    assert_eq!(first.transaction, id(1));
    assert_eq!(first.values, ["A:123", "B:1:123"]);
    assert!(
        worker
            .tick(id(2), ClockSnapshot::new(456).unwrap())
            .is_err()
    );
    worker.accept(id(1), 1).unwrap();
    assert!(matches!(poll(&mut worker), TextWorkerEvent::Accepted));
    worker
        .tick(id(2), ClockSnapshot::new(456).unwrap())
        .unwrap();
    let TextWorkerEvent::Candidate(second) = poll(&mut worker) else {
        panic!("candidate expected")
    };
    assert_eq!(second.values, ["A:123:456", "B:2:456"]);
    worker.accept(id(2), 2).unwrap();
    assert!(matches!(poll(&mut worker), TextWorkerEvent::Accepted));
    worker
        .tick(id(3), ClockSnapshot::new(789).unwrap())
        .unwrap();
    loop {
        match worker.poll() {
            Err(_) => break,
            Ok(None) => thread::sleep(Duration::from_millis(1)),
            Ok(Some(_)) => {
                retire(&mut worker);
                panic!("partial candidate after pair failure");
            }
        }
    }
    retire(&mut worker);
}
