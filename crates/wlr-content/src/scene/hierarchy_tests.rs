use super::*;
use serde_json::json;

fn placement(origin: [f32; 3], scale: [f32; 3], angle: f32) -> Placement {
    Placement {
        origin,
        scale,
        angles: [0.0, 0.0, angle],
        visible: true,
    }
}

fn close(a: [f32; 3], b: [f32; 3]) -> bool {
    a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4)
}

#[test]
fn compose_scales_rotates_and_offsets_the_local_origin() {
    let parent = placement(
        [100.0, 50.0, 2.0],
        [2.0, 3.0, 4.0],
        std::f32::consts::FRAC_PI_2,
    );
    let local = placement([10.0, 1.0, 1.0], [0.5, 2.0, 1.0], 0.25);
    let world = parent.compose(&local);
    // (10·2, 1·3) rotated by 90° = (−3, 20).
    assert!(close(world.origin, [97.0, 70.0, 6.0]), "{world:?}");
    assert_eq!(world.scale, [1.0, 6.0, 4.0]);
    assert!((world.angles[2] - (std::f32::consts::FRAC_PI_2 + 0.25)).abs() < 1e-6);
    // Identity parent at the origin leaves the child as authored.
    let identity = placement([0.0; 3], [1.0; 3], 0.0);
    assert_eq!(identity.compose(&local), local);
}

#[test]
fn compose_is_associative_over_a_chain() {
    let a = placement([5.0, 7.0, 0.0], [2.0, 2.0, 1.0], 0.3);
    let b = placement([3.0, -4.0, 0.0], [0.5, 1.5, 1.0], -0.7);
    let c = placement([1.0, 2.0, 0.0], [3.0, 1.0, 1.0], 0.1);
    let left = a.compose(&b).compose(&c);
    let right = a.compose(&b.compose(&c));
    assert!(close(left.origin, right.origin), "{left:?} {right:?}");
    assert!(close(left.scale, right.scale));
    assert!(close(left.angles, right.angles));
}

#[test]
fn visibility_is_inherited_and_colour_is_not_part_of_placement() {
    let mut parent = placement([0.0; 3], [1.0; 3], 0.0);
    parent.visible = false;
    let child = placement([1.0, 0.0, 0.0], [1.0; 3], 0.0);
    assert!(!parent.compose(&child).visible);
    parent.visible = true;
    assert!(parent.compose(&child).visible);
}

#[test]
fn links_follow_ids_and_world_composes_root_first() {
    let objects = vec![
        json!({"id":10,"image":"a","origin":"100 100 0","scale":"2 2 1"}),
        json!({"id":11,"parent":10,"image":"b","origin":"10 0 0","scale":"0.5 0.5 1"}),
        json!({"id":12,"parent":11,"text":"c","origin":"4 0 0"}),
        json!({"id":13,"image":"d"}),
    ];
    let links = Links::parse(&objects, "scene.json").unwrap();
    assert_eq!(links.parent(1), Some(0));
    assert_eq!(links.parent(2), Some(1));
    assert_eq!(links.parent(3), None);
    assert!(links.linked(0) && links.linked(2) && !links.linked(3));
    assert_eq!(links.descendants(0), [1, 2]);
    assert_eq!(links.ancestors(2).collect::<Vec<_>>(), [1, 0]);
    let world = WorldObjects::resolve(&objects, [200, 100], &json!({}), "scene.json").unwrap();
    // 100 + 2·10 = 120; then 120 + (2·0.5)·4 = 124.
    assert_eq!(world.get(&objects, 1)["origin"], json!([120.0, 100.0, 0.0]));
    assert_eq!(world.get(&objects, 1)["scale"], json!([1.0, 1.0, 1.0]));
    assert_eq!(world.get(&objects, 2)["origin"], json!([124.0, 100.0, 0.0]));
    // Roots, parents included, are borrowed unchanged.
    assert_eq!(world.get(&objects, 0), &objects[0]);
    assert_eq!(world.get(&objects, 3), &objects[3]);
}

#[test]
fn a_child_without_origin_sits_on_its_parent_and_inherits_hidden_user_visibility() {
    let objects = vec![
        json!({"id":1,"image":"a","origin":"30 40 0","visible":{"user":"show","value":true}}),
        json!({"id":2,"parent":1,"image":"b"}),
    ];
    let props = json!({"show":{"type":"bool","value":false}});
    let world = WorldObjects::resolve(&objects, [200, 100], &props, "scene.json").unwrap();
    let child = world.get(&objects, 1);
    assert_eq!(child["origin"], json!([30.0, 40.0, 0.0]));
    assert_eq!(child["visible"], json!(false));
}

#[test]
fn a_root_parent_without_origin_uses_the_loader_default_centre() {
    let objects = vec![
        json!({"id":1,"image":"a"}),
        json!({"id":2,"parent":1,"image":"b","origin":"5 0 0"}),
    ];
    let world = WorldObjects::resolve(&objects, [200, 100], &json!({}), "scene.json").unwrap();
    assert_eq!(world.get(&objects, 1)["origin"], json!([105.0, 50.0, 0.0]));
}

fn parse_error(objects: &[serde_json::Value]) -> String {
    Links::parse(objects, "scene.json").unwrap_err().to_string()
}

#[test]
fn missing_ambiguous_and_malformed_parents_are_errors() {
    let missing = parse_error(&[json!({"id":1,"parent":99,"image":"a"})]);
    assert!(missing.contains("parent 99 names no object"), "{missing}");
    let ambiguous = parse_error(&[
        json!({"id":1,"image":"a"}),
        json!({"id":1,"image":"b"}),
        json!({"id":2,"parent":1,"image":"c"}),
    ]);
    assert!(ambiguous.contains("names several objects"), "{ambiguous}");
    let malformed = parse_error(&[json!({"id":1,"parent":"1","image":"a"})]);
    assert!(malformed.contains("not an object id"), "{malformed}");
    // `null` means no parent.
    assert!(
        Links::parse(&[json!({"id":1,"parent":null,"image":"a"})], "s")
            .unwrap()
            .parent(0)
            .is_none()
    );
}

#[test]
fn cycles_are_errors_including_self_parent() {
    let own = parse_error(&[json!({"id":1,"parent":1,"image":"a"})]);
    assert!(own.contains("parent cycle"), "{own}");
    let pair = parse_error(&[
        json!({"id":7,"parent":9,"image":"a"}),
        json!({"id":8,"parent":7,"image":"b"}),
        json!({"id":9,"parent":8,"image":"c"}),
        json!({"id":10,"parent":9,"image":"d"}),
    ]);
    assert!(pair.contains("parent cycle"), "{pair}");
}

#[test]
fn chains_deeper_than_the_bound_are_errors() {
    let chain = |len: usize| -> Vec<serde_json::Value> {
        (0..len)
            .map(|i| {
                if i == 0 {
                    json!({"id":0,"image":"a"})
                } else {
                    json!({"id":i,"parent":i - 1,"image":"a"})
                }
            })
            .collect()
    };
    // MAX_DEPTH ancestors above the deepest object: accepted.
    assert!(Links::parse(&chain(MAX_DEPTH + 1), "s").is_ok());
    let deep = parse_error(&chain(MAX_DEPTH + 2));
    assert!(deep.contains("deeper than 32"), "{deep}");
}

#[test]
fn parented_particles_are_refused_but_text_with_placeholder_particle_is_not() {
    let refused = Links::parse(
        &[
            json!({"id":1,"image":"a"}),
            json!({"id":2,"parent":1,"particle":"particles/p.json"}),
        ],
        "s",
    )
    .unwrap_err();
    assert!(
        matches!(refused, ContentError::Unsupported { .. }),
        "{refused}"
    );
    assert!(
        Links::parse(
            &[
                json!({"id":1,"image":"a"}),
                json!({"id":2,"parent":1,"text":"x","particle":"None"}),
            ],
            "s",
        )
        .is_ok()
    );
}
