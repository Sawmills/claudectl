#![cfg(unix)]

#[test]
fn release_census_replays_the_december_12_roll() {
    let output = std::process::Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/release_census_test.py"
        ))
        .arg("-v")
        .output()
        .expect("run release census tests");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
