use super::*;

fn current() -> VisualBinding {
    VisualBinding {
        connection_generation: 3,
        surface_generation: 5,
        geometry_revision: 7,
        size: SurfaceSize {
            physical: PhysicalSize {
                width: 1440,
                height: 900,
            },
            css_size: [960, 600],
            scale120: 180,
        },
    }
}

#[test]
fn exact_visual_identity_and_nonce_round_trip_with_no_early_receipt() {
    let binding = current();
    assert_eq!(super::binding(&binding_value(binding)).unwrap(), binding);
    let request = VisualWithdrawalRequest {
        sequence: 99,
        expected: binding,
    };
    let receipt = VisualWithdrawalReceipt { request, binding };
    assert_eq!(super::receipt(&receipt_value(receipt)).unwrap(), receipt);
    let mut state = State {
        binding: Some(binding),
        supported: true,
        ..State::default()
    };
    assert!(state.withdrawn(receipt).is_err());
    state.accept(request).unwrap();
    assert!(
        state.fence(request).is_err(),
        "event loop has not consumed request"
    );
    assert_eq!(state.take(), Some(request));
    assert_eq!(state.take(), None);
    state.fence(request).unwrap();
    state.withdrawn(receipt).unwrap();
    assert!(
        state.accept(request).is_err(),
        "permanent fence cannot be reopened"
    );
}

#[test]
fn every_stale_binding_component_and_unsupported_profile_refuses_withdrawal() {
    let binding = current();
    for stale in [
        VisualBinding {
            connection_generation: 4,
            ..binding
        },
        VisualBinding {
            surface_generation: 6,
            ..binding
        },
        VisualBinding {
            geometry_revision: 8,
            ..binding
        },
        VisualBinding {
            size: SurfaceSize {
                scale120: 120,
                ..binding.size
            },
            ..binding
        },
    ] {
        let mut state = State {
            binding: Some(binding),
            supported: true,
            ..State::default()
        };
        assert!(
            state
                .accept(VisualWithdrawalRequest {
                    sequence: 99,
                    expected: stale
                })
                .is_err()
        );
        assert!(state.take().is_none());
    }
    let mut state = State {
        binding: Some(binding),
        ..State::default()
    };
    assert!(
        state
            .accept(VisualWithdrawalRequest {
                sequence: 99,
                expected: binding
            })
            .is_err()
    );
    let mut value = binding_value(binding);
    value["logical"] = json!([0, 600]);
    assert!(super::binding(&value).is_err());
}
