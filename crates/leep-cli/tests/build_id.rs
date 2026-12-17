//! The label of a build in a checkout is read from its `state.json`.

use leep_cli::state::State;
use leep_core::build::checkout_base;

#[test]
fn the_base_is_found_in_a_state_file_as_it_is_written() {
    let id = "0123456789ab".to_string() + &"c".repeat(52);
    let state = State {
        base: Some(id.parse().unwrap()),
        ..State::default()
    };
    let json = serde_json::to_vec(&state).unwrap();
    assert_eq!(checkout_base(&json), Some(*b"0123456789ab"));
    assert_eq!(
        checkout_base(&serde_json::to_vec(&State::default()).unwrap()),
        None
    );
}
