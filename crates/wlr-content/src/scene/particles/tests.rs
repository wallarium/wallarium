use super::*;
use serde_json::json;

const STILL: super::super::LayerParallax = super::super::LayerParallax {
    depth: [0.; 2],
    pivot: [0.; 2],
};

#[path = "../../../tests/support/particle.rs"]
pub(super) mod fixture;

#[test]
fn zero_scale_layer_admits_worldspace_trail_and_rope_bases_only() {
    let name = "particles/1.json";
    let props = json!({});
    let object = json!({"origin":"250 800 0","scale":"0 3 1","angles":"0 0 -0.192"});
    let mut placement = placement::compose(&object, None, [200, 200], &props, name).unwrap();
    for renderer in ["spritetrail", "rope", "ropetrail"] {
        // Test the placement rule independently of the pinned shader libraries
        // required for full spritetrail material admission.
        let renderer = parse_renderer(&json!({"name":renderer}), &props, name).unwrap();
        let has_trail_or_rope = matches!(renderer, Renderer::Trail(_) | Renderer::Rope(_));
        assert!(has_trail_or_rope);
        placement.worldspace = true;
        validate_trail_basis(&placement, has_trail_or_rope, name).unwrap();
        placement.worldspace = false;
        assert!(matches!(
            validate_trail_basis(&placement, has_trail_or_rope, name),
            Err(ContentError::Unsupported { asset, feature }) if asset == name
                && feature == "non-worldspace trail or rope particles on a zero-scale (singular) layer basis"
        ));
    }
}

#[test]
fn children_share_remaining_texture_budget_with_an_already_decoded_image() {
    let fixture = fixture::Fixture::new();
    let mut root = fixture::node();
    root["children"] = json!([{"name":"particles/leaf.json"}]);
    fixture.node("root", &root);
    let mut leaf = fixture::node();
    leaf["material"] = json!("materials/distinct.json");
    fixture.node("leaf", &leaf);
    fixture.write("materials/distinct.json", br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["distinct"]}]}"#);
    fixture.write("materials/distinct.tex", &fixture::texture([17; 4]));
    let limits = crate::Limits {
        scene_decoded_bytes: 8,
        ..crate::Limits::default()
    };
    let assets = Assets::open(&fixture.0, None, limits).unwrap();
    let mut budget = 0;
    let mut atlases = crate::particle_atlas::AtlasRegistry::default();
    let image = super::super::load_texture(&assets, "original", &mut budget).unwrap();
    assert_eq!(image.rgba.len(), 4);
    let props = json!({});
    let general = json!({"orthogonalprojection":{"width":200,"height":200}});
    let object = json!({"origin":"100 100 0"});
    let error = load(
        &assets,
        &object,
        "particles/root.json",
        Context {
            props: &props,
            general: &general,
            parallax: STILL,
            budget: &mut budget,
            atlases: &mut atlases,
            options: None,
        },
        &mut Traversal::default(),
    )
    .unwrap_err();
    assert!(
        matches!(error, ContentError::Invalid { .. }),
        "child decode must refuse the exhausted remaining byte budget"
    );
    assert_eq!(
        budget, 8,
        "only the prior image and parent decode were retained before refusal"
    );
}

#[test]
fn appended_compound_preserves_an_existing_tint_slot_source_and_original_identity() {
    let fixture = fixture::Fixture::new();
    let mut root = fixture::node();
    root["children"] = json!([{"name":"particles/leaf.json"}]);
    fixture.node("root", &root);
    fixture.node("leaf", &fixture::node());
    let assets = Assets::open(&fixture.0, None, crate::Limits::default()).unwrap();
    let mut budget = 0;
    let mut atlases = crate::particle_atlas::AtlasRegistry::default();
    let source = "export function update(v) { return v; }";
    let identity = crate::PropertyIdentity {
        object_index: 2,
        effect_index: 3,
        pass_index: 0,
    };
    let target = crate::Vec3Target::TintColor {
        image: 0,
        effect: 0,
    };
    let module =
        crate::PropertyModule::tint_color(identity, target, source.into(), [0.2, 0.3, 0.4])
            .unwrap();
    let slot = module.slot;
    let mut scene = crate::Scene {
        draw_order: None,
        parallax: None,
        camera_zoom: crate::CameraZoom::ONE,
        shake: None,
        width: 200,
        height: 200,
        clear_color: [0., 0., 0., 1.],
        images: vec![crate::SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            parallax_depth: [0.; 2],
            perspective: false,
            source: crate::ImageSource::Texture(
                super::super::load_texture(&assets, "original", &mut budget).unwrap(),
            ),
            origin: [100., 100., 0.],
            size: [1.; 2],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![crate::ImageEffect::Tint(crate::Tint {
                mask: None,
                alpha: 1.,
                color: [0.2, 0.3, 0.4],
                slot: Some(slot),
                enabled: true,
                blend_mode: 0,
            })],
            puppet: None,
            mesh: None,
        }],
        particles: Vec::new(),
        particle_atlases: Vec::new(),
        sounds: Vec::new(),
        property_animations: Vec::new(),
        property_modules: vec![module],
        bloom: None,
    };
    let props = json!({});
    let general = json!({"orthogonalprojection":{"width":200,"height":200}});
    let object = json!({"origin":"100 100 0"});
    scene.particles.extend(
        load(
            &assets,
            &object,
            "particles/root.json",
            Context {
                props: &props,
                general: &general,
                parallax: STILL,
                budget: &mut budget,
                atlases: &mut atlases,
                options: None,
            },
            &mut Traversal::default(),
        )
        .unwrap(),
    );
    crate::property::validate_targets(&scene).unwrap();
    assert_eq!(scene.particles.len(), 2);
    assert_eq!(scene.property_modules.len(), 1);
    let module = &scene.property_modules[0];
    assert_eq!(module.slot, slot);
    assert_eq!(module.identity, identity);
    assert_eq!(module.target, target);
    assert_eq!(module.source, source);
}

#[test]
fn atlas_material_default_one_overbright_is_preserved_and_other_semantic_variants_refuse() {
    let pass = json!({"cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled","textures":["atlas/sheet"],"combos":{},"constantshadervalues":{"ui_editor_properties_overbright":1}});
    atlas_material_state(&pass, "material").unwrap();
    for (key, value) in [
        ("cullmode", json!("back")),
        ("depthtest", json!("enabled")),
        ("depthwrite", json!("enabled")),
        ("combos", json!({"SPRITESHEETBLEND":1})),
        ("combos", json!({"UNKNOWN":0})),
        ("combos", json!([])),
        (
            "constantshadervalues",
            json!({"ui_editor_properties_overbright":65}),
        ),
        ("constantshadervalues", json!({"unknown":1})),
        ("textures", json!(["atlas/sheet", "another"])),
    ] {
        let mut wrong = pass.clone();
        wrong[key] = value;
        assert!(atlas_material_state(&wrong, "material").is_err(), "{key}");
    }
}

/// Decision `particles/combo-default-inactive`: a combo spelled at its
/// `genericparticle` default selects nothing (3431767464 leaves4: CUTOUT 0).
#[test]
fn particle_combos_at_shader_default_are_inactive() {
    let base = json!({"cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled","textures":["atlas/sheet"]});
    let mut pass = base.clone();
    pass["combos"] = json!({"CUTOUT":0,"REFRACT":0,"LIGHTING":0,"DOUBLESIDEDLIGHTING":0,"FOG":1});
    atlas_material_state(&pass, "material").unwrap();
    particle_material_state(&pass, "material", false).unwrap();
    let mut refract = base.clone();
    refract["combos"] = json!({"REFRACT":1,"CUTOUT":0,"FOG":1});
    particle_material_state(&refract, "material", true).unwrap();
    for combos in [
        json!({"CUTOUT":1}),
        json!({"FOG":0}),
        json!({"LIGHTING":1}),
        json!({"CUTOUT":"0"}),
    ] {
        let mut wrong = base.clone();
        wrong["combos"] = combos.clone();
        assert!(
            atlas_material_state(&wrong, "material").is_err(),
            "{combos}"
        );
        let mut wrong = refract.clone();
        wrong["combos"]
            .as_object_mut()
            .expect("object")
            .extend(combos.as_object().expect("object").clone());
        assert!(
            particle_material_state(&wrong, "material", true).is_err(),
            "{combos}"
        );
    }
}

#[test]
fn sequence_frame_blending_defaults_on_and_flag_two_disables_it() {
    let fixture = fixture::Fixture::new();
    for (flags, expected) in [
        (None, true),
        (Some(0), true),
        (Some(2), false),
        (Some(3), false),
    ] {
        let mut node = fixture::node();
        node.as_object_mut().unwrap().remove("flags");
        if let Some(flags) = flags {
            node["flags"] = json!(flags);
        }
        fixture.node("root", &node);
        let scene = crate::load_scene(&fixture.0, None).unwrap();
        assert_eq!(scene.particles[0].frame_blend, expected, "{flags:?}");
    }
}

#[test]
fn sequence_multiplier_defaults_modes_and_malformed_scalars_are_explicit() {
    let fixture = fixture::Fixture::new();
    let mut node = fixture::node();
    for mode in [None, Some(json!(null)), Some(json!("sequence"))] {
        let mut default = fixture::node();
        if let Some(mode) = mode {
            default["animationmode"] = mode;
        }
        fixture.node("root", &default);
        assert_eq!(
            crate::load_scene(&fixture.0, None).unwrap().particles[0].sequence_multiplier,
            1.
        );
    }
    for value in [
        None,
        Some(json!(null)),
        Some(json!(0)),
        Some(json!(0.5)),
        Some(json!(1)),
        Some(json!(2)),
        Some(json!(3)),
        Some(json!(1024)),
    ] {
        node.as_object_mut().unwrap().remove("sequencemultiplier");
        if let Some(value) = &value {
            node["sequencemultiplier"] = value.clone();
        }
        node["animationmode"] = json!("sequence");
        fixture.node("root", &node);
        let scene = crate::load_scene(&fixture.0, None).unwrap();
        assert_eq!(
            scene.particles[0].sequence_multiplier,
            value.and_then(|value| value.as_f64()).unwrap_or(1.) as f32
        );
    }
    for (key, value, unsupported) in [
        ("animationmode", json!("once"), true),
        ("animationmode", json!("loop"), true),
        ("animationmode", json!(7), false),
        ("sequencemultiplier", json!(-1), true),
        ("sequencemultiplier", json!(1025), true),
        ("sequencemultiplier", json!("2"), false),
        ("sequencemultiplier", json!([]), false),
        ("sequencemultiplier", json!({}), false),
        ("sequencemultiplier", json!(1e100), false),
    ] {
        let mut wrong = fixture::node();
        wrong[key] = value;
        fixture.node("root", &wrong);
        let error = crate::load_scene(&fixture.0, None).unwrap_err();
        assert_eq!(
            matches!(error, ContentError::Unsupported { .. }),
            unsupported,
            "{key}: {error}"
        );
    }
}

#[test]
fn oscillatealpha_defaults_effective_lifetime_and_order_refusals_use_public_loader() {
    let fixture = fixture::Fixture::new();
    let mut node = fixture::node();
    node["operator"] = json!([{"name":"oscillatealpha"}]);
    fixture.node("root", &node);
    let defaults = crate::load_scene(&fixture.0, None).unwrap();
    assert_eq!(
        defaults.particles[0].alpha_oscillation,
        Some(ParticleAlphaOscillation {
            frequency: [0., 10.],
            scale: [0., 1.],
            phase: [0., std::f32::consts::TAU]
        })
    );
    let operator =
        json!({"name":"oscillatealpha","frequencymin":20,"frequencymax":50,"scalemin":0.2});
    node["operator"] = json!([{"name":"movement","drag":0},{"name":"sizechange","endvalue":0.05},operator.clone()]);
    fixture.node("root", &node);
    fixture.scene(json!([{"particle":"particles/root.json","origin":"100 100 0","instanceoverride":{"lifetime":2}}]));
    let actual_shaped = crate::load_scene(&fixture.0, None).unwrap();
    assert_eq!(actual_shaped.particles[0].lifetime, [20.; 2]);
    assert_eq!(actual_shaped.particles[0].size_changes.len(), 1);
    assert_eq!(
        actual_shaped.particles[0]
            .alpha_oscillation
            .unwrap()
            .frequency,
        [20., 50.]
    );
    for operations in [
        json!([operator.clone(), operator.clone()]),
        json!([{"name":"alphafade"},{"name":"alphafade"},operator.clone()]),
        json!([operator.clone(),{"name":"alphafade"},{"name":"alphafade"}]),
        json!([{"name":"oscillatealpha","blending":"multiply"}]),
        json!([{"name":"oscillatealpha","unknown":0}]),
    ] {
        node["operator"] = operations;
        fixture.node("root", &node);
        assert!(
            matches!(
                crate::load_scene(&fixture.0, None),
                Err(ContentError::Unsupported { .. })
            ),
            "duplicates/blending/unknown fields cannot silently default"
        );
    }
    for (field, value) in [
        ("frequencymin", json!(-1)),
        ("frequencymax", json!(1025)),
        ("scalemin", json!(-0.1)),
        ("scalemax", json!(1.1)),
        ("phasemin", json!(2)),
        ("phasemax", json!(1000001)),
        ("frequencymin", json!("1")),
        ("scalemin", json!(null)),
        ("phasemax", json!(1e100)),
    ] {
        let mut wrong = json!({"name":"oscillatealpha","phasemax":1});
        wrong[field] = value;
        node["operator"] = json!([wrong]);
        fixture.node("root", &node);
        assert!(
            crate::load_scene(&fixture.0, None).is_err(),
            "malformed/bounded {field}"
        );
    }
}

#[test]
fn translucent_sprite_material_is_typed_and_static_states_remain_strict() {
    let fixture = fixture::Fixture::new();
    assert_eq!(
        crate::load_scene(&fixture.0, None).unwrap().particles[0].blend,
        ParticleBlend::Additive,
        "existing additive static defaults unchanged"
    );
    let pass = json!({"shader":"genericparticle","blending":"translucent","textures":["original"],"cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled","combos":{},"constantshadervalues":{}});
    fixture.write(
        "materials/original.json",
        &serde_json::to_vec(&json!({"passes":[pass.clone()]})).unwrap(),
    );
    assert_eq!(
        crate::load_scene(&fixture.0, None).unwrap().particles[0].blend,
        ParticleBlend::Translucent
    );
    for (key, value) in [
        ("cullmode", json!("back")),
        ("depthtest", json!("enabled")),
        ("depthwrite", json!("enabled")),
        ("combos", json!({"LIGHTING":1})),
        ("constantshadervalues", json!({"unknown":0})),
        ("textures", json!(["original", "another"])),
        ("target", json!("_rt_unknown")),
        ("unknown", json!(0)),
        ("blending", json!("normal")),
        ("blending", json!(17)),
    ] {
        let mut changed = pass.clone();
        changed[key] = value;
        fixture.write(
            "materials/original.json",
            &serde_json::to_vec(&json!({"passes":[changed]})).unwrap(),
        );
        assert!(
            crate::load_scene(&fixture.0, None).is_err(),
            "new static translucent material must refuse {key}"
        );
    }
}

#[test]
fn colorchange_defaults_actual_shaped_rgb_lifetime_and_alpha_composition_remain_typed() {
    let fixture = fixture::Fixture::new();
    let mut node = fixture::node();
    node["operator"] = json!([{"name":"colorchange"}]);
    fixture.node("root", &node);
    assert_eq!(
        crate::load_scene(&fixture.0, None).unwrap().particles[0].color_change,
        Some(ParticleColorChange {
            start_time: 0.,
            end_time: 1.,
            start_value: [1.; 3],
            end_value: [1.; 3]
        })
    );
    node["initializer"] = json!([{"name":"lifetimerandom","min":2,"max":2}]);
    let change = json!({"name":"colorchange","startvalue":[1.,0.5137254901960784,0.5137254901960784],"endvalue":[1.,0.8352941176470589,0.5725490196078431]});
    node["operator"] = json!([{"name":"movement"},{"name":"alphafade","fadeintime":0.1,"fadeouttime":0.1},{"name":"angularmovement"},change.clone()]);
    fixture.node("root", &node);
    fixture.scene(json!([{"particle":"particles/root.json","origin":"100 100 0","instanceoverride":{"colorn":"0.7215686274509804 0.8784313725490196 1","alpha":0.69,"lifetime":1.33,"speed":0.01}}]));
    let scene = crate::load_scene(&fixture.0, None).unwrap();
    let system = &scene.particles[0];
    assert_eq!(system.lifetime, [2.66; 2]);
    assert_eq!(system.color_min, [1.; 3]);
    assert_eq!(system.color_multiplier, [0.72156864, 0.8784314, 1.]);
    assert_eq!(system.alpha_multiplier, 0.69);
    assert_eq!((system.fade_in, system.fade_out), (0.1, 0.1));
    let actual = system.color_change.unwrap();
    assert_eq!((actual.start_time, actual.end_time), (0., 1.));
    assert_eq!(actual.start_value, [1., 0.5137255, 0.5137255]);
    assert_eq!(actual.end_value, [1., 0.8352941, 0.57254905]);
    for operations in [
        json!([change.clone(), change.clone()]),
        json!([{"name":"colorchange","blending":"multiply"}]),
        json!([{"name":"colorchange","unknown":0}]),
    ] {
        node["operator"] = operations;
        fixture.node("root", &node);
        assert!(matches!(
            crate::load_scene(&fixture.0, None),
            Err(ContentError::Unsupported { .. })
        ));
    }
    for (field, value) in [
        ("starttime", json!(-0.1)),
        ("endtime", json!(1.1)),
        ("starttime", json!(0.9)),
        ("startvalue", json!([1.1, 0., 0.])),
        ("endvalue", json!([0., -0.1, 0.])),
        ("startvalue", json!([1., 1.])),
        ("endvalue", json!("NaN 1 1")),
        ("starttime", json!(1e100)),
    ] {
        let mut wrong = json!({"name":"colorchange","endtime":0.8});
        wrong[field] = value;
        node["operator"] = json!([wrong]);
        fixture.node("root", &node);
        assert!(
            crate::load_scene(&fixture.0, None).is_err(),
            "bounded/malformed colorchange {field}"
        );
    }
}

#[test]
fn turbulent_velocity_defaults_selected_profiles_and_malformed_fields_remain_bounded() {
    let fixture = fixture::Fixture::new();
    let mut node = fixture::node();
    node["initializer"] = json!([{"name":"turbulentvelocityrandom"}]);
    fixture.node("root", &node);
    let defaults = crate::load_scene(&fixture.0, None).unwrap().particles[0]
        .turbulent_velocity
        .unwrap();
    assert_eq!(
        defaults,
        ParticleTurbulentVelocity {
            speed: [100., 250.],
            scale: 1.,
            offset: 0.,
            forward: [0., 1., 0.],
            right: [0., 0., 1.],
            time_scale: 1.,
            phase: [0., 1.]
        }
    );
    for (speed, scale, offset) in [([250., 260.], 0.1, 0.), ([35., 100.], 0.5, 3.)] {
        node["initializer"] = json!([{"name":"velocityrandom","min":[-100,-100,0],"max":[-50,-15,0]},{"name":"turbulentvelocityrandom","speedmin":speed[0],"speedmax":speed[1],"scale":scale,"offset":offset},{"name":"rotationrandom"}]);
        fixture.node("root", &node);
        let scene = crate::load_scene(&fixture.0, None).unwrap();
        assert_eq!(scene.particles[0].velocity_min, [-100., -100., 0.]);
        let field = scene.particles[0].turbulent_velocity.unwrap();
        assert_eq!(field.speed, speed);
        assert_eq!(field.scale, scale);
        assert_eq!(field.offset, offset);
    }
    for initializers in [
        json!([{"name":"turbulentvelocityrandom"},{"name":"turbulentvelocityrandom"}]),
        json!([{"name":"turbulentvelocityrandom","blending":0}]),
        json!([{"name":"unknowninitializer"}]),
        json!([{"name":"turbulentvelocityrandom"},{"name":"velocityrandom"}]),
    ] {
        node["initializer"] = initializers;
        fixture.node("root", &node);
        assert!(matches!(
            crate::load_scene(&fixture.0, None),
            Err(ContentError::Unsupported { .. })
        ));
    }
    for (key, value) in [
        ("speedmin", json!(-1)),
        ("speedmax", json!(99)),
        ("scale", json!(2.1)),
        ("scale", json!(-0.1)),
        ("offset", json!(1e100)),
        ("forward", json!([0, 0, 0])),
        ("right", json!([1, 2])),
        ("timescale", json!(1_000_001)),
        ("phasemin", json!(2)),
        ("phasemax", json!("bad")),
    ] {
        let mut init = json!({"name":"turbulentvelocityrandom"});
        init[key] = value;
        node["initializer"] = json!([init]);
        fixture.node("root", &node);
        assert!(
            crate::load_scene(&fixture.0, None).is_err(),
            "invalid turbulence {key}"
        );
    }
}

#[test]
fn eventdeath_fireworks_own_properties_finite_bursts_graph_bounds_and_refusals() {
    let fixture = fixture::Fixture::new();
    let mut parent = fixture::node();
    parent["children"] = json!([{"name":"particles/distort.json","type":"eventdeath"},{"name":"particles/flare.json","type":"eventdeath"},{"name":"particles/hit.json","type":"eventdeath","flags":0},{"name":"particles/stars.json","type":"eventdeath"}]);
    fixture.node("root", &parent);
    for (name, count) in [
        ("distort", 1),
        ("flare", 1),
        ("hit", 150),
        ("stars", 50),
        ("static", 1),
    ] {
        let mut child = fixture::node();
        child["starttime"] = json!(0);
        child["maxcount"] = json!(count.max(4));
        child["emitter"] = json!([{"name":"sphererandom","rate":0,"instantaneous":count}]);
        child["initializer"] = json!([{"name":"lifetimerandom","min":0.5,"max":0.5}]);
        if name == "flare" {
            child["children"] = json!([{"name":"particles/static.json"}]);
        }
        fixture.node(name, &child);
    }
    fixture.scene(json!([{"particle":"particles/root.json","origin":"120 70 3","scale":"2 3 -4","instanceoverride":{"lifetime":2,"count":2,"rate":3,"speed":2,"alpha":0.25,"colorn":[0.2,0.3,0.4]}}]));
    let scene = crate::load_scene(&fixture.0, None).unwrap();
    assert_eq!(scene.particles.len(), 1);
    let root = &scene.particles[0];
    assert_eq!(root.max_count, 16);
    assert_eq!(root.lifetime, [20.; 2]);
    assert_eq!(root.speed, 2.);
    assert_eq!((root.rate, root.playback_rate), (2., 3.));
    assert_eq!(root.event_children.len(), 4);
    for (record, count) in root.event_children.iter().zip([1, 1, 150, 50]) {
        assert_eq!((record.max_count, record.probability), (20, 1.));
        let child = &record.systems[0];
        assert_eq!(child.emission_burst, Some(count));
        assert_eq!(child.max_count, count.max(4));
        assert_eq!(child.lifetime, [0.5; 2]);
        assert_eq!(child.speed, 2.);
        assert_eq!(child.alpha_multiplier, 1.);
        assert_eq!(child.color_multiplier, [1.; 3]);
        assert_eq!(child.rate, 0.);
    }
    assert_eq!(
        root.event_children[1].systems.len(),
        2,
        "static descendants remain in authored DFS bundle"
    );
    parent["children"] = json!([{"name":"particles/flare.json","type":"eventdeath"},{"name":"particles/static.json"}]);
    fixture.node("root", &parent);
    assert!(
        matches!(crate::load_scene(&fixture.0,None),Err(ContentError::Unsupported{feature,..}) if feature=="mixed static/event child sibling ordering")
    );
    for record in [
        json!({"name":"particles/hit.json","type":"eventcustom"}),
        json!({"name":"particles/hit.json","type":"eventdeath","flags":1}),
        json!({"name":"particles/hit.json","type":"eventdeath","setcontrolpoints":true}),
    ] {
        parent["children"] = json!([record]);
        fixture.node("root", &parent);
        assert!(matches!(
            crate::load_scene(&fixture.0, None),
            Err(ContentError::Unsupported { .. })
        ));
    }
    for (key, value) in [
        ("probability", json!(-0.1)),
        ("maxcount", json!(0)),
        ("maxcount", json!(1.5)),
        ("probability", json!(1e100)),
    ] {
        let mut record = json!({"name":"particles/hit.json","type":"eventdeath"});
        record[key] = value;
        parent["children"] = json!([record]);
        fixture.node("root", &parent);
        assert!(crate::load_scene(&fixture.0, None).is_err());
    }
    parent["children"] = json!([{"name":"particles/leaf.json","type":"eventdeath"}]);
    fixture.node("root", &parent);
    for emitter in [
        json!({"name":"sphererandom","rate":0,"instantaneous":0}),
        json!({"name":"sphererandom","rate":1,"instantaneous":1}),
        json!({"name":"sphererandom","rate":0,"instantaneous":1,"delay":1}),
        json!({"name":"sphererandom","rate":0,"instantaneous":1,"duration":1}),
    ] {
        let mut leaf = fixture::node();
        leaf["starttime"] = json!(0);
        leaf["emitter"] = json!([emitter]);
        fixture.node("leaf", &leaf);
        assert!(matches!(
            crate::load_scene(&fixture.0, None),
            Err(ContentError::Unsupported { .. })
        ));
    }
    let mut leaf = fixture::node();
    leaf["starttime"] = json!(0);
    leaf["emitter"] = json!([{"name":"sphererandom","rate":0,"instantaneous":1}]);
    leaf["children"] = json!([{"name":"particles/root.json","type":"eventdeath"}]);
    fixture.node("leaf", &leaf);
    assert!(
        matches!(
            crate::load_scene(&fixture.0, None),
            Err(ContentError::Invalid { .. })
        ),
        "event/static active-path cycle remains refused"
    );
    leaf["children"] = json!([{"name":"particles/stars.json","type":"eventdeath","maxcount":64}]);
    fixture.node("leaf", &leaf);
    parent["children"] = json!([{"name":"particles/leaf.json","type":"eventdeath","maxcount":64}]);
    fixture.node("root", &parent);
    assert!(
        matches!(
            crate::load_scene(&fixture.0, None),
            Err(ContentError::Invalid { .. })
        ),
        "weighted runtime graph budget is checked, no silent slot truncation"
    );
}

/// Sparks of sparks: the speed of the layer is one factor at every depth, and the
/// other layer settings stay with the layer's own particles.
#[test]
fn the_layer_speed_reaches_event_children_of_every_depth_once() {
    let fixture = fixture::Fixture::new();
    let mut root = fixture::node();
    root["children"] = json!([{"name":"particles/hit.json","type":"eventdeath"}]);
    fixture.node("root", &root);
    for (name, children) in [
        (
            "hit",
            json!([{"name":"particles/spark.json","type":"eventdeath"}]),
        ),
        ("spark", json!([])),
    ] {
        let mut child = fixture::node();
        child["starttime"] = json!(0);
        child["emitter"] = json!([{"name":"sphererandom","rate":0,"instantaneous":1}]);
        child["children"] = children;
        fixture.node(name, &child);
    }
    let load = |modifiers| {
        fixture.scene(json!([{"particle":"particles/root.json","instanceoverride":modifiers}]));
        crate::load_scene(&fixture.0, None)
            .unwrap()
            .particles
            .remove(0)
    };
    let plain = load(json!({}));
    let slow = load(json!({"speed":0.3,"rate":0.5,"count":2,"lifetime":2,"size":3,"alpha":0.5}));
    assert_eq!((plain.speed, slow.speed), (1., 0.3));
    let (mut plain, mut slow) = (&plain, &slow);
    for depth in 1..=2 {
        plain = &plain.event_children[0].systems[0];
        slow = &slow.event_children[0].systems[0];
        assert_eq!((plain.speed, slow.speed), (1., 0.3), "depth {depth}");
        let rest = |child: &ParticleSystem| {
            (
                child.lifetime,
                (child.playback_rate, child.emission_burst),
                (child.size, child.size_multiplier),
                (child.alpha_multiplier, child.color_multiplier),
                (child.velocity_min, child.velocity_max, child.gravity),
            )
        };
        assert_eq!(rest(slow), rest(plain), "depth {depth}");
    }
}

#[test]
fn swirl_size_defaults_static_scales_and_both_alpha_orders_use_public_loader() {
    let fixture = fixture::Fixture::new();
    let mut parent = fixture::node();
    parent["children"] = json!([{"name":"particles/swirl.json","scale":[1,1,1]},{"name":"particles/swirl.json","scale":[0.55,0.55,0.55]}]);
    fixture.node("root", &parent);
    let mut swirl = fixture::node();
    swirl["maxcount"] = json!(12);
    swirl["starttime"] = json!(2);
    swirl["emitter"] = json!([{"name":"sphererandom","rate":5}]);
    swirl["initializer"] = json!([{"name":"lifetimerandom","min":2,"max":2},{"name":"sizerandom","min":600,"max":600},{"name":"angularvelocityrandom","min":[0,0,-10],"max":[0,0,-30]}]);
    let size = json!({"name":"oscillatesize","scalemin":0.9,"scalemax":1.1});
    let fade = json!({"name":"alphafade","fadeintime":0.1,"fadeouttime":0.1});
    let opacity = json!({"name":"oscillatealpha","scalemin":0.3});
    swirl["operator"] = json!([{"name":"movement"},fade.clone(),{"name":"angularmovement"},{"name":"colorchange","startvalue":[1,0,0],"endvalue":[1,0.70980392,0.24313725]},size.clone(),opacity.clone()]);
    fixture.node("swirl", &swirl);
    let scene = crate::load_scene(&fixture.0, None).unwrap();
    assert_eq!(scene.particles.len(), 3);
    for index in [1, 2] {
        let system = &scene.particles[index];
        assert_eq!(system.lifetime, [2.; 2]);
        assert_eq!(system.size, [600.; 2]);
        assert_eq!(system.start_time, 2.);
        assert_eq!(system.rate, 5.);
        assert_eq!(
            system.alpha_composition,
            ParticleAlphaComposition::FadeThenOscillation
        );
        assert_eq!(
            system.size_oscillation,
            Some(ParticleSizeOscillation {
                frequency: [0., 10.],
                scale: [0.9, 1.1],
                phase: [0., std::f32::consts::TAU]
            })
        );
        assert_eq!(system.alpha_oscillation.unwrap().scale, [0.3, 1.]);
        assert_eq!(system.angular_motion.unwrap().velocity_min, [0., 0., -10.]);
        assert_eq!(system.angular_motion.unwrap().velocity_max, [0., 0., -30.]);
    }
    assert_eq!(scene.particles[1].placement.model[0][0], 1.);
    assert_eq!(scene.particles[2].placement.model[0][0], 0.55);
    swirl["operator"] = json!([opacity.clone(), fade.clone(), size.clone()]);
    fixture.node("swirl", &swirl);
    let reversed = crate::load_scene(&fixture.0, None).unwrap();
    assert_eq!(
        reversed.particles[1].alpha_composition,
        ParticleAlphaComposition::OscillationThenFade
    );
    for operators in [
        json!([size.clone(), size.clone()]),
        json!([size.clone(),{"name":"sizechange"}]),
        json!([{"name":"sizechange"},size.clone()]),
        json!([fade.clone(), fade.clone(), opacity.clone()]),
        json!([opacity.clone(), fade.clone(), fade.clone()]),
        json!([{"name":"oscillatesize","blending":"multiply"}]),
        json!([opacity.clone(),{"name":"alphafade","blending":"multiply"}]),
    ] {
        swirl["operator"] = operators;
        fixture.node("swirl", &swirl);
        assert!(matches!(
            crate::load_scene(&fixture.0, None),
            Err(ContentError::Unsupported { .. })
        ));
    }
    for (key, value) in [
        ("frequencymin", json!(-1)),
        ("frequencymax", json!(1025)),
        ("scalemin", json!(1.2)),
        ("scalemax", json!(-1)),
        ("phasemax", json!(1e100)),
        ("phase", json!(0)),
        ("scalemax", json!("bad")),
    ] {
        let mut invalid = size.clone();
        invalid[key] = value;
        swirl["operator"] = json!([invalid]);
        fixture.node("swirl", &swirl);
        assert!(
            crate::load_scene(&fixture.0, None).is_err(),
            "malformed/bounded size {key}"
        );
    }
    swirl["operator"] = json!([{"name":"oscillatesize"}]);
    fixture.node("swirl", &swirl);
    assert_eq!(
        crate::load_scene(&fixture.0, None).unwrap().particles[1]
            .size_oscillation
            .unwrap()
            .scale,
        [0.8, 1.2]
    );
}

#[test]
fn fireworks_alpha_assignment_order_and_bounded_fields_use_public_loader() {
    let fixture = fixture::Fixture::new();
    let mut node = fixture::node();
    let change =
        json!({"name":"alphachange","starttime":0.5,"endtime":0.6,"startvalue":0,"endvalue":1});
    let oscillator = json!({"name":"oscillatealpha","frequencymin":30,"frequencymax":30,"phasemax":0.1,"scalemin":0,"blendinstart":0,"blendinend":0});
    node["operator"] = json!([oscillator.clone(), change.clone()]);
    fixture.node("root", &node);
    let scene = crate::load_scene(&fixture.0, None).unwrap();
    assert_eq!(
        scene.particles[0].alpha_composition,
        ParticleAlphaComposition::OscillationThenChange
    );
    assert_eq!(
        scene.particles[0].alpha_change,
        Some(ParticleAlphaChange {
            time: [0.5, 0.6],
            value: [0., 1.]
        })
    );
    node["operator"] = json!([change.clone(), oscillator.clone()]);
    fixture.node("root", &node);
    assert_eq!(
        crate::load_scene(&fixture.0, None).unwrap().particles[0].alpha_composition,
        ParticleAlphaComposition::ChangeThenOscillation
    );
    for operators in [
        json!([change.clone(), change.clone()]),
        json!([change.clone(),{"name":"alphafade"},oscillator.clone()]),
        json!([{"name":"alphachange","blendinstart":0}]),
    ] {
        node["operator"] = operators;
        fixture.node("root", &node);
        assert!(matches!(
            crate::load_scene(&fixture.0, None),
            Err(ContentError::Unsupported { .. })
        ));
    }
    for invalid_change in [
        json!({"name":"alphachange","starttime":0.8,"endtime":0.2}),
        json!({"name":"alphachange","endvalue":1.1}),
        json!({"name":"alphachange","startvalue":1e100}),
    ] {
        node["operator"] = json!([invalid_change]);
        fixture.node("root", &node);
        assert!(matches!(
            crate::load_scene(&fixture.0, None),
            Err(ContentError::Invalid { .. })
        ));
    }
}

#[test]
fn continuous_fireworks_defaults_order_and_unknown_fields_use_public_loader() {
    let fixture = fixture::Fixture::new();
    let mut node = fixture::node();
    node["operator"] = json!([{"name":"movement","drag":3.5,"gravity":[0,-1000,0]},{"name":"sizechange","starttime":0.5},{"name":"turbulence","scale":0.01,"speedmax":1500},{"name":"oscillatealpha","frequencymin":5,"frequencymax":20,"scalemin":0.5}]);
    fixture.node("root", &node);
    let loaded = crate::load_scene(&fixture.0, None).unwrap();
    assert_eq!(
        loaded.particles[0].turbulence,
        Some(ParticleTurbulence {
            speed: [500., 1500.],
            phase: [0.; 2],
            scale: 0.01,
            time_scale: 0.01,
            mask: [1., 1., 0.],
            audio: None,
        })
    );
    node["operator"] = json!([{"name":"movement"},{"name":"turbulence"}]);
    fixture.node("root", &node);
    assert_eq!(
        crate::load_scene(&fixture.0, None).unwrap().particles[0]
            .turbulence
            .unwrap()
            .scale,
        0.005
    );
    for operators in [
        json!([{"name":"turbulence"},{"name":"movement"}]),
        json!([{"name":"movement"},{"name":"turbulence"},{"name":"turbulence"}]),
        json!([{"name":"movement"},{"name":"turbulence","audio":0}]),
    ] {
        node["operator"] = operators;
        fixture.node("root", &node);
        assert!(matches!(
            crate::load_scene(&fixture.0, None),
            Err(ContentError::Unsupported { .. })
        ));
    }
    // Decision `particles/turbulence-with-oscillateposition`: oscillateposition rides on the continuous path.
    node["operator"] = json!([{"name":"movement"},{"name":"turbulence"},
        {"name":"oscillateposition","scalemin":5,"scalemax":15}]);
    fixture.node("root", &node);
    let loaded = crate::load_scene(&fixture.0, None).unwrap();
    assert!(loaded.particles[0].turbulence.is_some());
    assert_eq!(loaded.particles[0].oscillation_scale, [5., 15.]);
    for (key, value) in [
        ("scale", json!(-1)),
        ("speedmin", json!(2000)),
        ("timescale", json!(1e100)),
        ("mask", json!([1, 1, 2])),
    ] {
        node["operator"] = json!([{"name":"movement"},{"name":"turbulence","speedmax":1500}]);
        node["operator"][1][key] = value;
        fixture.node("root", &node);
        assert!(
            matches!(
                crate::load_scene(&fixture.0, None),
                Err(ContentError::Invalid { .. })
            ),
            "{key}"
        );
    }
    node["operator"] = json!([]);
    node["flags"] = json!(8);
    fixture.node("root", &node);
    assert!(
        matches!(crate::load_scene(&fixture.0,None),Err(ContentError::Unsupported {feature,..}) if feature=="particle flags other than worldspace/no frame blending/perspective")
    );
}

#[test]
fn pointer_attraction_retains_order_relative_to_movement() {
    let fixture = fixture::Fixture::new();
    let mut node = fixture::node();
    node["controlpoint"] = json!([{"id":0,"flags":1}]);
    node["operator"] = json!([
        {"name":"controlpointattract","scale":12},
        {"name":"movement"},
        {"name":"controlpointattract","scale":15}
    ]);
    fixture.node("root", &node);
    let loaded = crate::load_scene(&fixture.0, None).unwrap();
    let attractions = &loaded.particles[0].control_points.attractions;
    assert_eq!(attractions.len(), 2);
    assert!(attractions[0].before_movement);
    assert_eq!(attractions[0].scale, 12.);
    assert!(!attractions[1].before_movement);
    assert_eq!(attractions[1].scale, 15.);

    node["operator"] = json!([{"name":"controlpointattract"}]);
    fixture.node("root", &node);
    let loaded = crate::load_scene(&fixture.0, None).unwrap();
    assert!(!loaded.particles[0].control_points.attractions[0].before_movement);
}

#[test]
fn pointer_attraction_rejects_duplicate_movement_in_any_order() {
    let fixture = fixture::Fixture::new();
    let mut node = fixture::node();
    node["controlpoint"] = json!([{"id":0,"flags":1}]);
    let movement = json!({"name":"movement"});
    let dragged_movement = json!({"name":"movement","drag":0.5});
    let attraction = json!({"name":"controlpointattract"});
    for operators in [
        json!([movement, attraction, movement]),
        json!([attraction, movement, movement]),
        json!([movement, dragged_movement, attraction]),
    ] {
        node["operator"] = operators;
        fixture.node("root", &node);
        assert!(
            matches!(
                crate::load_scene(&fixture.0, None),
                Err(ContentError::Unsupported { feature, .. })
                    if feature == "ordered duplicate movement with pointer attraction"
            ),
            "operators {}",
            node["operator"]
        );
    }

    for (operators, before_movement) in [
        (json!([attraction, movement]), true),
        (json!([movement, attraction]), false),
    ] {
        node["operator"] = operators;
        fixture.node("root", &node);
        let loaded = crate::load_scene(&fixture.0, None).unwrap();
        let attractions = &loaded.particles[0].control_points.attractions;
        assert_eq!(attractions.len(), 1);
        assert_eq!(attractions[0].before_movement, before_movement);
    }
}

#[test]
fn pointer_attraction_rejects_ropetrail_and_accepts_rope_chain() {
    let fixture = fixture::Fixture::new();
    let mut node = fixture::node();
    node["controlpoint"] = json!([{"id":0,"flags":1}]);
    node["operator"] = json!([{"name":"controlpointattract"}]);
    node["renderer"] = json!([{"name":"ropetrail"}]);
    fixture.node("root", &node);
    assert!(matches!(
        crate::load_scene(&fixture.0, None),
        Err(ContentError::Unsupported { feature, .. })
            if feature == "particle ropetrail with pointer attraction"
    ));

    node["renderer"] = json!([{"name":"rope"}]);
    fixture.node("root", &node);
    let loaded = crate::load_scene(&fixture.0, None).unwrap();
    let system = &loaded.particles[0];
    assert!(matches!(
        system.rope,
        Some(crate::ParticleRope::Chain { .. })
    ));
    assert_eq!(system.control_points.attractions.len(), 1);
}

#[test]
fn pointer_attraction_contributes_to_negative_drag_envelope() {
    let fixture = fixture::Fixture::new();
    let mut node = fixture::node();
    node["controlpoint"] = json!([{"id":0,"flags":1}]);
    node["initializer"] = json!([{"name":"lifetimerandom","min":2,"max":2}]);
    for (drag, scale, accepted) in [(-100, 120, false), (-100, 0, true), (100, 120, true)] {
        node["operator"] = json!([
            {"name":"movement","drag":drag},
            {"name":"controlpointattract","scale":scale}
        ]);
        fixture.node("root", &node);
        let loaded = crate::load_scene(&fixture.0, None);
        if accepted {
            assert!(loaded.is_ok(), "drag {drag}, scale {scale}");
        } else {
            assert!(matches!(
                loaded,
                Err(ContentError::Invalid { reason, .. })
                    if reason == "particle drag exceeds finite lifetime motion envelope"
            ));
        }
    }
}

#[test]
fn pointer_attraction_drag_envelope_bounds_unscaled_velocity() {
    let fixture = fixture::Fixture::new();
    let mut node = fixture::node();
    node["controlpoint"] = json!([{"id":0,"flags":1}]);
    node["initializer"] = json!([{"name":"lifetimerandom","min":2,"max":2}]);
    for speed in [1e-10, 0.] {
        fixture.scene(json!([{
            "particle":"particles/root.json",
            "origin":"100 100 0",
            "instanceoverride":{"speed":speed}
        }]));
        for (drag, scale, accepted) in [(-50, 120, false), (-50, 0, true), (0, 120, true)] {
            node["operator"] = json!([
                {"name":"movement","drag":drag},
                {"name":"controlpointattract","scale":scale}
            ]);
            fixture.node("root", &node);
            let loaded = crate::load_scene(&fixture.0, None);
            if accepted {
                assert!(loaded.is_ok(), "speed {speed}, drag {drag}, scale {scale}");
            } else {
                assert!(
                    matches!(
                        loaded,
                        Err(ContentError::Invalid { reason, .. })
                            if reason == "particle drag exceeds finite lifetime motion envelope"
                    ),
                    "speed {speed}, drag {drag}, scale {scale}"
                );
            }
        }
    }
}

#[test]
fn trail_and_refraction_profiles_normal_mips_and_native_shader_guard_remain_strict() {
    let props = json!({});
    assert!(matches!(
        parse_renderer(&json!({"name":"spritetrail"}), &props, "renderer").unwrap(),
        Renderer::Trail(ParticleTrail {
            length: 0.05,
            min_length: 0.,
            max_length: 10.
        })
    ));
    // 1427088854: the editor stores an unset bound as null (default).
    assert!(matches!(
        parse_renderer(
            &json!({"name":"spritetrail","length":0.02,"maxlength":5,"minlength":null}),
            &props,
            "renderer"
        )
        .unwrap(),
        Renderer::Trail(ParticleTrail {
            length: 0.02,
            min_length: 0.,
            max_length: 5.
        })
    ));
    assert!(matches!(
        parse_renderer(
            &json!({"name":"ropetrail","length":0.2}),
            &props,
            "renderer"
        )
        .unwrap(),
        Renderer::Rope(crate::ParticleRope::Trail { segments: 12, .. })
    ));
    assert!(matches!(
        parse_renderer(&json!({"name":"rope"}), &props, "renderer").unwrap(),
        Renderer::Rope(crate::ParticleRope::Chain { subdivision: 1 })
    ));
    for renderer in [
        json!({"name":"ropetrail","segments":4}),
        json!({"name":"rope","subdivision":17}),
        json!({"name":"sprite","orientation":"sideways"}),
        json!({"name":"sprite","orientation":"upright","flags":2}),
        json!({"name":"sprite","orientation":"fixed","axis":"0 0 0"}),
        json!({"name":"sprite","scale":1}),
        json!({"name":"spritetrail","unknown":0}),
        json!({"name":"spritetrail","minlength":3,"maxlength":2}),
    ] {
        assert!(parse_renderer(&renderer, &props, "renderer").is_err());
    }
    // Decision `particles/sprite-orientation`: upright with the renderer Worldspace bit has no axis (3047405322).
    assert!(matches!(
        parse_renderer(
            &json!({"name":"sprite","orientation":"upright","axis":"0 0 1","flags":1}),
            &props,
            "renderer"
        )
        .unwrap(),
        Renderer::Sprite(crate::ParticleOrientation::UprightInScene)
    ));
    assert!(matches!(
        parse_renderer(
            &json!({"name":"sprite","orientation":"fixed"}),
            &props,
            "renderer"
        )
        .unwrap(),
        Renderer::Sprite(crate::ParticleOrientation::Fixed {
            axis: [0., 0., 1.],
            world: false
        })
    ));
    assert!(matches!(
        parse_renderer(&json!({"name":"sprite","axis":"0 0 0"}), &props, "renderer").unwrap(),
        Renderer::Sprite(crate::ParticleOrientation::Screen { world: false })
    ));
    let pass = json!({"shader":"genericparticle","blending":"translucent","textures":["original","normal"],"cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled","combos":{"REFRACT":1},"constantshadervalues":{"ui_editor_properties_refract_amount":0.05}});
    particle_material_state(&pass, "material", true).unwrap();
    // Decision `particles/refraction-atlas-no-normal`: the normal slot is optional (Gusts_of_wind, 2937369405).
    let mut unmapped = pass.clone();
    unmapped["textures"] = json!(["original"]);
    particle_material_state(&unmapped, "material", true).unwrap();
    let flat = flat_normal().texture;
    assert_eq!(flat.mips[0].bytes[0], 0, "zero displacement mask");
    assert_eq!((flat.info.flags, flat.info.logical), (2, [1, 1]));
    for (key, value) in [
        ("combos", json!({"REFRACT":1,"LIGHTING":1})),
        (
            "constantshadervalues",
            json!({"ui_editor_properties_refract_amount":9}),
        ),
        ("textures", json!(["original", "normal", "extra"])),
        ("depthwrite", json!("enabled")),
    ] {
        let mut changed = pass.clone();
        changed[key] = value;
        assert!(particle_material_state(&changed, "material", true).is_err());
    }
    let fixture = fixture::Fixture::new();
    let mut chain = b"TEXV0005\0TEXI0001\0".to_vec();
    for value in [0u32, 2, 2, 2, 2, 2, 0] {
        chain.extend_from_slice(&value.to_le_bytes());
    }
    chain.extend_from_slice(b"TEXB0001\0");
    for value in [1u32, 2, 2, 2, 16] {
        chain.extend_from_slice(&value.to_le_bytes());
    }
    chain.extend_from_slice(&[64, 128, 7, 255].repeat(4));
    for value in [1u32, 1, 4] {
        chain.extend_from_slice(&value.to_le_bytes());
    }
    chain.extend_from_slice(&[32, 64, 8, 128]);
    fixture.write("materials/normal.tex", &chain);
    let assets = Assets::open(&fixture.0, None, crate::Limits::default()).unwrap();
    let mut charge = 0;
    let normal = refraction_normal(&assets, "normal", &mut charge, None)
        .unwrap()
        .texture;
    assert_eq!(normal.mips.len(), 2);
    assert_eq!(normal.mips[0].bytes, [64, 128, 7, 255].repeat(4));
    assert_eq!(normal.mips[1].bytes, [32, 64, 8, 128]);
    assert_eq!(normal.info.flags, 2);
    assert_eq!(charge, 20);
    fixture.write("materials/original.json",br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["original"],"cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled","combos":{},"constantshadervalues":{}}]}"#);
    let mut node = fixture::node();
    node["renderer"] = json!([{"name":"spritetrail"}]);
    fixture.node("root", &node);
    assert!(
        crate::load_scene(&fixture.0, None).unwrap().particles[0]
            .trail
            .is_some()
    );
    // Without the isolated compiler a changed source cannot be compared.
    fixture.write("shaders/genericparticle.frag", b"void main() {}");
    assert!(
        crate::load_scene(&fixture.0, None)
            .unwrap_err()
            .to_string()
            .contains("requires the shader worker")
    );
}

#[test]
fn static_particle_pixels_share_one_retained_charge_but_resolved_identity_stays_distinct() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<crate::PreparedStaticTexture>();
    let fixture = fixture::Fixture::new();
    let mut tex = fixture::texture([11, 22, 33, 44]);
    for offset in [26, 34, 63] {
        tex[offset..offset + 4].copy_from_slice(&2u32.to_le_bytes());
    }
    tex[71..75].copy_from_slice(&8u32.to_le_bytes());
    tex.extend_from_slice(&[55, 66, 77, 88]);
    fixture.write("materials/original.tex", &tex);
    let mut root = fixture::node();
    root["children"] = json!([{"name":"particles/leaf.json"}]);
    fixture.node("root", &root);
    fixture.node("leaf", &fixture::node());
    // Public preparation drops its registry before returning these owned systems.
    let scene = crate::load_scene(&fixture.0, None).unwrap();
    assert_eq!(scene.particles.len(), 2);
    let first = scene.particles[0].texture.static_image().unwrap();
    let second = scene.particles[1].texture.static_image().unwrap();
    assert!(std::ptr::eq(first, second));
    assert_eq!(first.rgba, [11, 22, 33, 44, 55, 66, 77, 88]);
    assert_eq!(scene.particles[0].texture.extent(&[]), Some([2, 1]));
    let mut systems = scene.particles;
    systems.remove(0);
    assert_eq!(systems[0].texture.static_image().unwrap().rgba.len(), 8);

    let mut assets = Assets::open(
        &fixture.0,
        None,
        crate::Limits {
            decoded_bytes: 8,
            scene_decoded_bytes: 12,
            ..crate::Limits::default()
        },
    )
    .unwrap();
    let mut registry = crate::particle_atlas::AtlasRegistry::default();
    let mut budget = 0;
    let props = json!({});
    let general = json!({"orthogonalprojection":{"width":200,"height":200}});
    let object = json!({"origin":"100 100 0"});
    let loaded = load(
        &assets,
        &object,
        "particles/root.json",
        Context {
            props: &props,
            general: &general,
            parallax: STILL,
            budget: &mut budget,
            atlases: &mut registry,
            options: None,
        },
        &mut Traversal::default(),
    )
    .unwrap();
    assert_eq!(loaded.len(), 2);
    assert_eq!(budget, 8, "hit precedes lowering request8 to remaining4");
    assert!(std::ptr::eq(
        loaded[0].texture.static_image().unwrap(),
        loaded[1].texture.static_image().unwrap()
    ));
    // A different validated relative path has its own identity even for equal bytes.
    fixture.write("materials/other.tex", &tex);
    assert!(
        registry
            .load(&assets, "other", &mut budget, &mut || Ok(()))
            .is_err()
    );
    assert_eq!(budget, 8);
    assets.limits.scene_decoded_bytes = 20;
    let different = registry
        .load(&assets, "other", &mut budget, &mut || Ok(()))
        .unwrap();
    assert!(!std::ptr::eq(
        loaded[0].texture.static_image().unwrap(),
        different.static_image().unwrap()
    ));
    assert_eq!(
        budget, 16,
        "a distinct path retains and charges a second allocation"
    );
}

#[test]
fn disabled_instance_omits_missing_assets_without_resources_but_keeps_typed_preflight() {
    let fixture = fixture::Fixture::new();
    let assets = Assets::open(&fixture.0, None, crate::Limits::default()).unwrap();
    let props = json!({"switch":{"value":false}});
    let general = json!({"orthogonalprojection":{"width":200,"height":200}});
    let name = "particles/does-not-exist.json";
    let mut budget = 7;
    let mut atlases = crate::particle_atlas::AtlasRegistry::default();
    let mut traversal = Traversal {
        nodes_used: MAX_SYSTEMS,
        active_assets: vec![name.into()],
    };
    for enabled in [
        json!(false),
        json!({"value":false}),
        json!({"user":"switch"}),
    ] {
        let systems = load(
            &assets,
            &json!({"instanceoverride":{"enabled":enabled,"lifetime":-1}}),
            name,
            Context {
                props: &props,
                general: &general,
                parallax: STILL,
                budget: &mut budget,
                atlases: &mut atlases,
                options: None,
            },
            &mut traversal,
        )
        .unwrap();
        assert!(systems.is_empty());
        assert_eq!(budget, 7);
        assert_eq!(traversal.nodes_used, MAX_SYSTEMS);
        assert_eq!(traversal.active_assets, [name]);
    }
    for (instance, script) in [
        (json!(false), false),
        (json!({"enabled":1}), false),
        (json!({"enabled":{"user":"missing"}}), false),
        (
            json!({"enabled":{"value":false,"script":"return false;"}}),
            true,
        ),
    ] {
        let error = load(
            &assets,
            &json!({"instanceoverride":instance}),
            name,
            Context {
                props: &props,
                general: &general,
                parallax: STILL,
                budget: &mut budget,
                atlases: &mut atlases,
                options: None,
            },
            &mut traversal,
        )
        .unwrap_err();
        if script {
            assert!(
                matches!(error,ContentError::Unsupported{feature,..} if feature=="script outside supported tint color")
            );
        } else {
            assert!(matches!(error, ContentError::Invalid { .. }));
        }
    }
    let options = crate::SceneLoadOptions {
        shader_host: &crate::shader::worker::NoCompileHost,
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(30),
        cancel: &(|| true),
    };
    assert!(
        matches!(load(&assets,&json!({"instanceoverride":{"enabled":false}}),name,
        Context { props:&props,general:&general,parallax: STILL,budget:&mut budget,atlases:&mut atlases,options:Some(&options) },&mut traversal),Err(ContentError::Invalid{reason,..}) if reason=="scene preparation cancelled")
    );
    assert_eq!(budget, 7);
    for instance in [json!(null), json!({}), json!({"enabled":true})] {
        let error = load(
            &assets,
            &json!({"instanceoverride":instance}),
            name,
            Context {
                props: &props,
                general: &general,
                parallax: STILL,
                budget: &mut budget,
                atlases: &mut atlases,
                options: None,
            },
            &mut Traversal::default(),
        )
        .unwrap_err();
        assert!(
            matches!(error, ContentError::Invalid { reason, .. } if reason == "asset not found in project, package, or shared assets"),
            "active/default instance must still read its definition"
        );
    }
    fixture.scene(json!([{"particle":name,"instanceoverride":{"enabled":false}},{"image":"models/base.json"}]));
    let scene = crate::load_scene(&fixture.0, None).unwrap();
    assert!(scene.particles.is_empty());
    assert!(scene.particle_atlases.is_empty());
    assert_eq!(scene.images.len(), 1);
    assert!(matches!(
        scene.draw_order.as_deref(),
        Some([crate::SceneDraw::Image(0)])
    ));
    fixture.scene(json!([{"particle":name,"instanceoverride":{"enabled":false}}]));
    assert!(
        matches!(crate::load_scene(&fixture.0,None),Err(ContentError::Invalid{reason,..}) if reason=="scene contains no supported visible objects")
    );
}

#[test]
fn worldspace_system_bit_is_typed_separately_from_perspective_and_child_modes() {
    let fixture = fixture::Fixture::new();
    let mut root = fixture::node();
    let mut leaf = fixture::node();
    leaf["flags"] = json!(0);
    fixture.node("leaf", &leaf);
    root["children"] = json!([{"name":"particles/leaf.json"}]);
    for (bits, worldspace, perspective) in [
        (0, false, false),
        (1, true, false),
        (4, false, true),
        (5, true, true),
    ] {
        root["flags"] = json!(bits);
        fixture.node("root", &root);
        let scene = crate::load_scene(&fixture.0, None).unwrap();
        assert_eq!(scene.particles[0].placement.worldspace, worldspace);
        assert_eq!(scene.particles[0].perspective, perspective);
        assert!(
            !scene.particles[1].placement.worldspace,
            "children retain their own system mode"
        );
    }
    root["flags"] = json!(1);
    root["operator"] = json!([{"name":"movement","worldspace":true}]);
    fixture.node("root", &root);
    assert!(
        matches!(crate::load_scene(&fixture.0,None),Err(ContentError::Unsupported { feature,.. }) if feature=="particle movement worldspace")
    );
    root["operator"] = json!([]);
    root["flags"] = json!(9);
    fixture.node("root", &root);
    assert!(matches!(
        crate::load_scene(&fixture.0, None),
        Err(ContentError::Unsupported { .. })
    ));
}

#[test]
fn orientation_bases_are_right_handed_and_reduce_to_screen_on_the_view_axes() {
    use crate::ParticleOrientation as O;
    let identity = [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];
    assert_eq!(O::Screen { world: false }.basis(), None);
    // Upright about Y and fixed along Z are the screen basis in a 2D scene.
    let up_y = O::Upright { axis: [0., 2., 0.] };
    assert_eq!(up_y.basis(), Some((identity, false)));
    assert_eq!(O::UprightInScene.basis(), Some((identity, true)));
    let fixed_z = O::Fixed {
        axis: [0., 0., 1.],
        world: true,
    };
    assert_eq!(fixed_z.basis(), Some((identity, true)));
    // Upright about Z stands the quad on the view axis.
    let upright_z = O::Upright { axis: [0., 0., 1.] };
    assert_eq!(
        upright_z.basis(),
        Some(([[1., 0., 0.], [0., 0., 1.], [0., -1., 0.]], false))
    );
    // Degenerate projections fall back to another view axis, never NaN.
    for orientation in [
        O::Upright { axis: [1., 0., 0.] },
        O::Fixed {
            axis: [0., 1., 0.],
            world: false,
        },
    ] {
        let (basis, _) = orientation.basis().unwrap();
        assert!(basis.iter().flatten().all(|v| v.is_finite()));
        let [r, u, f] = basis;
        let cross = [
            r[1] * u[2] - r[2] * u[1],
            r[2] * u[0] - r[0] * u[2],
            r[0] * u[1] - r[1] * u[0],
        ];
        assert!(cross.iter().zip(f).all(|(a, b)| (a - b).abs() < 1e-6));
    }
}

#[test]
fn refract_amount_beyond_the_slider_is_bounded_by_eight() {
    // Decision `particles/refraction-wider-support`: 3047405322 halo_1_1 (additive, REFRACT, amount 2).
    let pass = |amount: f64| {
        json!({"shader":"genericparticle","blending":"additive","textures":["wave","normal"],
            "cullmode":"nocull","depthtest":"disabled","depthwrite":"disabled",
            "combos":{"REFRACT":1},
            "constantshadervalues":{"ui_editor_properties_refract_amount":amount,
                "ui_editor_properties_overbright":1}})
    };
    for amount in [2., -1., 8.] {
        particle_material_state(&pass(amount), "material", true).unwrap();
    }
    for amount in [8.5, -9.] {
        assert!(particle_material_state(&pass(amount), "material", true).is_err());
    }
}

/// One-level static TEX of `format` with 4x4 storage.
fn normal_tex(format: u32, flags: u32, logical: u32, payload: &[u8]) -> Vec<u8> {
    let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
    for value in [format, flags, 4, 4, logical, logical, 0] {
        tex.extend_from_slice(&value.to_le_bytes());
    }
    tex.extend_from_slice(b"TEXB0001\0");
    for value in [1, 1, 4, 4, u32::try_from(payload.len()).unwrap()] {
        tex.extend_from_slice(&value.to_le_bytes());
    }
    tex.extend_from_slice(payload);
    tex
}

/// `util/flatnormal` is BC3 with repeat sampling; the engine takes a normal map
/// in any TEX format and decodes X by it (`DecompressNormalWithMask`).
#[test]
fn refraction_normal_follows_the_tex_format() {
    let fixture = fixture::Fixture::new();
    // Alpha 127 everywhere, colour (255, 130, 0): the first block of flatnormal.
    let flat = [
        0x7f, 0x84, 0, 0, 0, 0, 0, 0, 0xc0, 0xff, 0x00, 0xfa, 0xff, 0xff, 0xff, 0xff,
    ];
    fixture.write("materials/bc3.tex", &normal_tex(4, 0, 4, &flat));
    fixture.write(
        "materials/rg.tex",
        &normal_tex(8, 0, 4, &[10, 200].repeat(16)),
    );
    fixture.write("materials/padded.tex", &normal_tex(4, 0, 3, &flat));
    fixture.write("materials/r8.tex", &normal_tex(9, 0, 4, &[9; 16]));
    let assets = Assets::open(&fixture.0, None, crate::Limits::default()).unwrap();
    let load = |name| refraction_normal(&assets, name, &mut 0, None);

    let bc3 = load("bc3").unwrap();
    assert_eq!(bc3.encoding, crate::NormalEncoding::BlockCompressed);
    assert_eq!(
        bc3.texture.info.sampling.address,
        crate::TextureAddress::Repeat
    );
    let [mask, y, _, x] = bc3.texture.mips[0].bytes[..4] else {
        unreachable!("RGBA8 texel")
    };
    assert_eq!((mask, x), (255, 127));
    assert!((126..=131).contains(&y), "flat Y is {y}");

    let rg = load("rg").unwrap();
    assert_eq!(rg.encoding, crate::NormalEncoding::Uncompressed);
    assert_eq!(rg.texture.mips[0].bytes, [255, 10, 0, 200].repeat(16));

    for refused in ["padded", "r8"] {
        assert!(matches!(
            load(refused),
            Err(ContentError::Unsupported { .. })
        ));
    }
}

#[test]
fn vortex_loads_with_defaults_audio_and_its_control_point() {
    let load = |operator: serde_json::Value| {
        let fixture = fixture::Fixture::new();
        let mut node = fixture::node();
        node["controlpoint"] = json!([{"id": 1, "offset": "10 20 0"}]);
        node["operator"] = json!([{"name": "movement", "drag": 1}, operator]);
        fixture.node("root", &node);
        crate::load_scene(&fixture.0, None).map(|scene| {
            let system = &scene.particles[0];
            assert_eq!(scene.reads_audio_spectrum(), system.operators_read_audio());
            system.control_points.vortices[0]
        })
    };
    let vortex = load(
        json!({"name": "vortex", "speedinner": 7500, "audioprocessingmode": 3,
        "audioprocessingbounds": "0.9 1"}),
    )
    .unwrap();
    assert_eq!((vortex.distance, vortex.speed), ([500., 650.], [7500., 0.]));
    assert_eq!((vortex.center, vortex.axis), ([0.; 3], [0., 0., 1.]));
    assert_eq!(vortex.audio.unwrap().bounds, [0.9, 1.]);
    let vortex = load(
        json!({"name": "vortex", "flags": 1, "controlpoint": 1, "axis": "0 2 0",
        "offset": "1 2 3"}),
    )
    .unwrap();
    assert!(vortex.infinite_axis && vortex.audio.is_none());
    assert_eq!((vortex.center, vortex.axis), ([11., 22., 3.], [0., 1., 0.]));
    for refused in [
        json!({"name": "vortex", "flags": 2}),
        json!({"name": "vortex", "unknown": 1}),
    ] {
        assert!(matches!(
            load(refused),
            Err(ContentError::Unsupported { .. })
        ));
    }
}

/// Part of the force without audio processing that `vortex` and `turbulence` kept at bounds 0-2
/// under a steady tone of 60 Hz (band 0), of 140 Hz (band 1) and of 60 Hz in the left
/// channel alone, measured on Wallpaper Engine 2.7.3 (decision
/// `particles/sound-emitter-loudest-band`).
#[test]
fn the_forces_answer_two_tones_as_measured_on_wallpaper_engine() {
    let measured = [
        ("vortex", json!({}), [0.233, 0.250, 0.022]),
        (
            "vortex",
            json!({"audioprocessingexponent": 1}),
            [0.484, 0.499, 0.149],
        ),
        (
            "vortex",
            json!({"audioprocessingexponent": 2}),
            [0.233, 0.248, 0.021],
        ),
        (
            "vortex",
            json!({"audioprocessingfrequencyend": 0}),
            [0.233, 0.001, 0.023],
        ),
        ("turbulence", json!({}), [0.251, 0.277, 0.021]),
        (
            "turbulence",
            json!({"audioprocessingexponent": 1}),
            [0.493, 0.520, 0.148],
        ),
    ];
    for (name, fields, shares) in measured {
        let fixture = fixture::Fixture::new();
        let mut node = fixture::node();
        let mut operator =
            json!({"name": name, "audioprocessingmode": 3, "audioprocessingbounds": "0 2"});
        for (key, value) in fields.as_object().unwrap() {
            operator[key] = value.clone();
        }
        node["operator"] = json!([{"name": "movement", "drag": 1}, operator]);
        fixture.node("root", &node);
        let system = &crate::load_scene(&fixture.0, None).unwrap().particles[0];
        let audio = match name {
            "vortex" => system.control_points.vortices[0].audio,
            _ => system.turbulence.unwrap().audio,
        };
        let sounds = [(0, [1., 1.]), (1, [1., 1.]), (0, [1., 0.])];
        for ((band, channels), share) in sounds.into_iter().zip(shares) {
            let spectrum = channels.map(|level| {
                let mut channel = [0.; 16];
                channel[band] = level;
                channel
            });
            let ours: f32 = audio.unwrap().response(&spectrum);
            assert!(
                (ours - share).abs() < 0.03,
                "{name} {fields} band {band} of {channels:?}: {ours}, not {share}"
            );
        }
    }
}

/// `dust_motes_0` of the engine has no `rate`, its spheres no `distancemax`.
#[test]
fn an_emitter_without_rate_and_distance_uses_the_engine_defaults() {
    for (name, shape) in [
        (
            "sphererandom",
            ParticleEmitterShape::Sphere {
                distance: [0., 256.],
            },
        ),
        (
            "boxrandom",
            ParticleEmitterShape::Box {
                distance_min: [0.; 3],
                distance_max: [256., 256., 0.],
            },
        ),
    ] {
        let fixture = fixture::Fixture::new();
        let mut node = fixture::node();
        node["emitter"] = json!([{"name": name}]);
        fixture.node("root", &node);
        let scene = crate::load_scene(&fixture.0, None).unwrap();
        assert_eq!(scene.particles[0].rate, 10.);
        assert_eq!(scene.particles[0].emitter_shape, shape);
    }
}

#[test]
fn an_emitter_that_only_names_its_audio_mode_listens_as_the_engine_does() {
    let fixture = fixture::Fixture::new();
    let mut node = fixture::node();
    node["emitter"] = json!([{"name": "sphererandom", "rate": 5, "audioprocessingmode": 3}]);
    fixture.node("root", &node);
    let scene = crate::load_scene(&fixture.0, None).unwrap();
    let audio = scene.particles[0].audio_emission.unwrap();
    assert_eq!((audio.bands, audio.bounds), ([0, 1], [0.8, 1.]));
    assert_eq!(audio.exponent, 2.);
}

/// Births a second at `rate` 40 and bounds 0-2 under a steady tone of 60 Hz (band
/// 0) and of 140 Hz (band 1), counted on Wallpaper Engine 2.7.3 (decision
/// `particles/sound-emitter-loudest-band`).
#[test]
fn an_emitter_answers_two_tones_as_measured_on_wallpaper_engine() {
    let measured = [
        (json!({}), [9.3, 10.]),
        (json!({"audioprocessingfrequencyend": 0}), [9.3, 0.]),
        (json!({"audioprocessingfrequencyend": 1}), [9.3, 10.]),
        (json!({"audioprocessingfrequencyend": 2}), [9.3, 10.]),
        (
            json!({"audioprocessingfrequencystart": 1, "audioprocessingfrequencyend": 1}),
            [0., 9.9],
        ),
        (
            json!({"audioprocessingfrequencystart": 1, "audioprocessingfrequencyend": 2}),
            [0.1, 9.8],
        ),
        (json!({"audioprocessingexponent": 1}), [19.4, 20.]),
        (json!({"audioprocessingexponent": 2}), [9.3, 10.]),
    ];
    for (fields, births) in measured {
        let fixture = fixture::Fixture::new();
        let mut node = fixture::node();
        let mut emitter = json!({"name": "sphererandom", "rate": 40,
            "audioprocessingmode": 3, "audioprocessingbounds": "0 2"});
        for (key, value) in fields.as_object().unwrap() {
            emitter[key] = value.clone();
        }
        node["emitter"] = json!([emitter]);
        fixture.node("root", &node);
        let system = &crate::load_scene(&fixture.0, None).unwrap().particles[0];
        for (band, births) in births.into_iter().enumerate() {
            let mut channel = [0.; 16];
            channel[band] = 1.;
            let response = system.audio_emission.unwrap().response(&[channel; 2]);
            let ours = system.rate * response;
            assert!((ours - births).abs() < 0.8, "{fields} band {band}: {ours}");
        }
    }
}
