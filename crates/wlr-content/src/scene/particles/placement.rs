use serde_json::Value;

use super::super::vector;
use crate::{ContentError, ParticlePlacement, invalid};

pub(super) fn compose(
    object: &Value,
    parent: Option<ParticlePlacement>,
    scene_size: [u32; 2],
    props: &Value,
    asset: &str,
) -> Result<ParticlePlacement, ContentError> {
    let origin = vector(object.get("origin"), [0.; 3], props, asset)?;
    let scale = vector(object.get("scale"), [1.; 3], props, asset)?;
    let angles = vector(object.get("angles"), [0.; 3], props, asset)?;
    if origin
        .iter()
        .chain(&scale)
        .chain(&angles)
        .any(|value| value.abs() > 1_000_000.)
    {
        return Err(invalid(
            asset,
            "particle transform input exceeds supported range",
        ));
    }
    let (sx, cx) = (-angles[0]).sin_cos();
    let (sy, cy) = angles[1].sin_cos();
    let (sz, cz) = (-angles[2]).sin_cos();
    let rotate = |point: [f32; 3]| {
        let q = [
            point[0],
            cx * point[1] - sx * point[2],
            sx * point[1] + cx * point[2],
        ];
        let q = [cy * q[0] + sy * q[2], q[1], -sy * q[0] + cy * q[2]];
        [cz * q[0] - sz * q[1], sz * q[0] + cz * q[1], q[2], 0.]
    };
    let mut model = [
        rotate([scale[0], 0., 0.]),
        rotate([0., scale[1], 0.]),
        rotate([0., 0., scale[2]]),
        [origin[0], -origin[1], origin[2], 1.],
    ];
    if let Some(parent) = parent {
        // Column-major composition retains shear; child placement never recenters the scene.
        model = std::array::from_fn(|column| {
            std::array::from_fn(|row| {
                (0..4)
                    .map(|axis| parent.model[axis][row] * model[column][axis])
                    .sum()
            })
        });
    } else {
        model[3][0] -= scene_size[0] as f32 * 0.5;
        model[3][1] += scene_size[1] as f32 * 0.5;
    }
    validate(model, asset)?;
    Ok(ParticlePlacement {
        worldspace: false,
        parallax_depth: parent.map_or([0.; 2], |parent| parent.parallax_depth),
        // The model lives in Y-down axes around the scene centre.
        pivot: parent.map_or([model[3][0], -model[3][1]], |parent| parent.pivot),
        model,
    })
}

fn validate(model: [[f32; 4]; 4], asset: &str) -> Result<(), ContentError> {
    if model
        .iter()
        .flatten()
        .any(|value| !value.is_finite() || value.abs() > 1_000_000.)
        || [model[0][3], model[1][3], model[2][3], model[3][3]] != [0., 0., 0., 1.]
    {
        return Err(invalid(
            asset,
            "particle placement is not a bounded affine matrix",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn apply(placement: ParticlePlacement, point: [f32; 3]) -> [f32; 3] {
        std::array::from_fn(|row| {
            placement.model[3][row]
                + (0..3)
                    .map(|column| placement.model[column][row] * point[column])
                    .sum::<f32>()
        })
    }

    #[test]
    fn asymmetric_point_child_rotation_retains_parent_nonuniform_scale_and_translation() {
        let props = json!({});
        let parent = compose(
            &json!({"origin":"120 70 3","scale":"2 3 -4"}),
            None,
            [200, 100],
            &props,
            "parent",
        )
        .unwrap();
        let child = compose(
            &json!({"origin":"5 7 11","angles":[0,0,std::f32::consts::FRAC_PI_2]}),
            Some(parent),
            [200, 100],
            &props,
            "child",
        )
        .unwrap();
        // Child (2,-3,5) rotates clockwise to (-3,-2,5), translates to
        // (2,-9,16), then parent scales and translates to (24,-47,-61).
        let actual = apply(child, [2., -3., 5.]);
        for (actual, expected) in actual.into_iter().zip([24., -47., -61.]) {
            assert!(
                (actual - expected).abs() < 1e-5,
                "point component {actual} != {expected}"
            );
        }
        let identity_child =
            compose(&json!({}), Some(parent), [200, 100], &props, "identity").unwrap();
        assert_eq!(
            identity_child, parent,
            "identity child must preserve exact parent matrix"
        );
    }

    #[test]
    fn all_axes_object_order_uses_independent_basis_reference() {
        let props = json!({});
        let model = compose(
            &json!({"origin":"100 50 0","angles":[0.3,-0.5,0.8]}),
            None,
            [200, 100],
            &props,
            "root",
        )
        .unwrap();
        // Independent f64 matrix product Rz(-.8) Ry(-.5) Rx(-.3) on (2,-3,5).
        let expected = [-1.6647786544635639, -0.2786959328597729, 5.9288144353361165];
        let actual = apply(model, [2., -3., 5.]);
        for axis in 0..3 {
            assert!(
                (f64::from(actual[axis]) - expected[axis]).abs() < 1e-5,
                "axis {axis}: {actual:?}"
            );
        }
    }

    #[test]
    fn placement_limits_apply_after_composition_and_allow_zero_negative_scale() {
        let props = json!({});
        let parent = compose(
            &json!({"scale":"1000 1000 1000"}),
            None,
            [200, 100],
            &props,
            "parent",
        )
        .unwrap();
        assert!(
            compose(
                &json!({"scale":"1001 1 1"}),
                Some(parent),
                [200, 100],
                &props,
                "overflow"
            )
            .is_err()
        );
        assert!(
            compose(
                &json!({"scale":"0 -1 1"}),
                None,
                [200, 100],
                &props,
                "valid"
            )
            .is_ok()
        );
        assert!(
            compose(
                &json!({"origin":"NaN 0 0"}),
                None,
                [200, 100],
                &props,
                "invalid"
            )
            .is_err()
        );
    }
}
