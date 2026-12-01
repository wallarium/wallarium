use wlr_script::{
    ClockSnapshot, MAX_TEXT_BYTES, ScriptError, TextBatchVm, TextProgram, TextTransaction,
};
fn id(sequence: u64) -> TextTransaction {
    TextTransaction {
        generation: 7,
        sequence,
        base_revision: sequence - 1,
    }
}
fn clock(ms: u64) -> ClockSnapshot {
    ClockSnapshot::new(ms).unwrap()
}
fn program(source: &str, initial: &str) -> TextProgram {
    TextProgram {
        properties: Vec::new(),
        source: source.to_owned(),
        initial: initial.to_owned(),
    }
}
#[test]
fn init_precedes_first_update_and_modules_have_isolated_state_and_shared_clock() {
    let programs = [
        program(
            "let prefix;export function init(v){prefix=v;return v+'!'}export function update(v){return prefix+':'+v+':'+Date.now()+':'+new Date().getTime()}",
            "A",
        ),
        program(
            "let n=0;export function update(v){return v+':'+(++n)+':'+new Date().getTime()}",
            "B",
        ),
    ];
    let mut vm = TextBatchVm::prepare(&programs, id(1), clock(123)).unwrap();
    assert_eq!(vm.candidate().unwrap().values, ["A:A!:123:123", "B:1:123"]);
    assert_eq!(vm.tick(id(2), clock(456)), Err(ScriptError::Busy));
    vm.accept(id(1), 1).unwrap();
    vm.tick(id(2), clock(456)).unwrap();
    assert_eq!(
        vm.candidate().unwrap().values,
        ["A:A:A!:123:123:456:456", "B:1:123:2:456"]
    );
}
#[test]
fn one_module_failure_faults_pair_without_exposing_partial_candidate() {
    let programs = [
        program("export function update(v){return v+'x'}", "A"),
        program(
            "let n=0;export function update(v){if(++n>1)throw Error('private');return v}",
            "B",
        ),
    ];
    let mut vm = TextBatchVm::prepare(&programs, id(1), clock(0)).unwrap();
    assert_eq!(vm.candidate().unwrap().values, ["Ax", "B"]);
    vm.accept(id(1), 1).unwrap();
    assert!(vm.tick(id(2), clock(1)).is_err());
    assert_eq!(vm.candidate(), Err(ScriptError::Faulted));
    assert_eq!(vm.tick(id(2), clock(1)), Err(ScriptError::Faulted));
}
#[test]
fn reject_and_stale_receipts_are_terminal() {
    let programs = [program("export function update(v){return v}", "A")];
    let mut vm = TextBatchVm::prepare(&programs, id(1), clock(0)).unwrap();
    assert_eq!(vm.accept(id(2), 2), Err(ScriptError::StaleTransaction));
    assert_eq!(vm.candidate(), Err(ScriptError::Faulted));
    let mut vm = TextBatchVm::prepare(&programs, id(1), clock(0)).unwrap();
    vm.reject();
    assert_eq!(vm.candidate(), Err(ScriptError::Faulted));
}
#[test]
fn only_bounded_primitive_strings_cross_the_boundary() {
    for value in [
        "42",
        "new String('x')",
        "({toString(){return 'x'}})",
        "'x'.repeat(4097)",
        "'\\0'",
        "Promise.resolve('x')",
        "'\\ud800'",
        "'\\udc00'",
    ] {
        let source = format!("export function update(v){{return {value}}}");
        assert!(
            TextBatchVm::prepare(&[program(&source, "")], id(1), clock(0)).is_err(),
            "{value}"
        );
    }
    let source = "export function update(v){return '\\u0430'.repeat(2048)}";
    let vm = TextBatchVm::prepare(&[program(source, "")], id(1), clock(0)).unwrap();
    assert_eq!(vm.candidate().unwrap().values[0].len(), MAX_TEXT_BYTES);
    assert!(
        TextBatchVm::prepare(
            &[program(
                "export function update(v){return v}",
                &"x".repeat(MAX_TEXT_BYTES + 1)
            )],
            id(1),
            clock(0)
        )
        .is_err()
    );
}
#[test]
fn date_constructor_does_not_expose_native_wall_clock_through_static_inheritance() {
    let source = r#"export function update(v){
      if(Object.getPrototypeOf(Date)!==Object.getPrototypeOf(function(){}))throw Error('native constructor exposed');
      if(Object.getPrototypeOf(new Date()).constructor!==Date)throw Error('prototype constructor exposed');
      return String(new Date().getTime())+':'+String(new Date().constructor.now())+':'+String(Date.now());
    }"#;
    let vm = TextBatchVm::prepare(&[program(source, "")], id(1), clock(123)).unwrap();
    assert_eq!(vm.candidate().unwrap().values, ["123:123:123"]);
}
#[test]
fn date_parsing_year_mutation_and_utc_access_are_real_native_date_operations() {
    let source = "let end=new Date('2019-12-25T00:00:00Z');export function update(v){end.setUTCFullYear(new Date().getUTCFullYear());return end.toISOString()+':'+Date.UTC(2026,11,25)}";
    let vm = TextBatchVm::prepare(&[program(source, "")], id(1), clock(1_798_156_680_000)).unwrap();
    assert_eq!(
        vm.candidate().unwrap().values,
        ["2026-12-25T00:00:00.000Z:1798156800000"]
    );
}
#[test]
fn endless_init_and_update_fail_with_the_existing_bounded_budget() {
    for source in [
        "export function init(v){while(true){}}export function update(v){return v}",
        "export function update(v){while(true){}}",
    ] {
        assert!(matches!(
            TextBatchVm::prepare(&[program(source, "")], id(1), clock(0)),
            Err(ScriptError::BudgetExceeded)
        ));
    }
}

#[test]
fn checkbox_and_text_schema_applies_typed_overrides_before_init_and_update() {
    use wlr_script::TextProperty;
    let source = "export const scriptProperties=createScriptProperties().addCheckbox({name:'full',value:true}).addText({name:'separator',value:':' }).finish(); export function init(v){return scriptProperties.full?'24':'12'} export function update(v){return v+scriptProperties.separator+new Date().getUTCMinutes()}";
    let mut p = program(source, "ignored");
    p.properties = vec![
        ("full".into(), TextProperty::Checkbox(false)),
        ("separator".into(), TextProperty::Text(" / ".into())),
    ];
    let vm = TextBatchVm::prepare(&[p], id(1), clock(60_000)).unwrap();
    assert_eq!(vm.candidate().unwrap().values, ["12 / 1"]);
    let vm = TextBatchVm::prepare(&[program(source, "")], id(1), clock(120_000)).unwrap();
    assert_eq!(vm.candidate().unwrap().values, ["24:2"]);
}

#[test]
fn property_overrides_require_complete_matching_schema_and_cannot_pollute_prototypes() {
    use wlr_script::TextProperty;
    for source in [
        "export function update(v){return v}",
        "const p=createScriptProperties().addCheckbox({name:'full',value:true});export function update(v){return v}",
        "const p=createScriptProperties().addText({name:'full',value:'x'}).finish();export function update(v){return v}",
        "const p=createScriptProperties().addCheckbox({name:'different',value:true}).finish();export function update(v){return v}",
    ] {
        let mut p = program(source, "A");
        p.properties = vec![("full".into(), TextProperty::Checkbox(false))];
        assert!(
            TextBatchVm::prepare(&[p], id(1), clock(0)).is_err(),
            "{source}"
        );
    }
    let mut p = program(
        "const p=createScriptProperties().addText({name:'__proto__',value:'default'}).finish();export function update(v){return p.__proto__+':'+String(({}).polluted)}",
        "",
    );
    p.properties = vec![("__proto__".into(), TextProperty::Text("own".into()))];
    assert_eq!(
        TextBatchVm::prepare(&[p], id(1), clock(0))
            .unwrap()
            .candidate()
            .unwrap()
            .values,
        ["own:undefined"]
    );
}

#[test]
fn property_count_names_and_aggregate_are_bounded_without_coercion() {
    use wlr_script::TextProperty;
    for properties in [
        vec![("x".repeat(129), TextProperty::Checkbox(true))],
        vec![("duplicate".into(), TextProperty::Checkbox(true)); 2],
        (0..33)
            .map(|i| (format!("p{i}"), TextProperty::Checkbox(false)))
            .collect(),
        (0..3)
            .map(|i| (format!("p{i}"), TextProperty::Text("x".repeat(4096))))
            .collect(),
    ] {
        let mut p = program("export function update(v){return v}", "");
        p.properties = properties;
        assert!(TextBatchVm::prepare(&[p], id(1), clock(0)).is_err());
    }
}
