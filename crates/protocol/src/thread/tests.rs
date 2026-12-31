use super::*;

fn vector(name: &str) -> String {
    let format = include_str!("../../../../docs/threads-vectors.md");
    let values = format
        .split("```")
        .find(|block| block.starts_with("\nthread id\n"));
    let mut found = String::new();
    let mut lines = values.unwrap_or_default().lines();
    lines.find(|line| *line == name);
    for line in lines.take_while(|line| line.starts_with("  ")) {
        found.push_str(line.trim());
    }
    assert!(!found.is_empty(), "no printed value `{name}`");
    found
}

#[test]
fn hashes_match_the_printed_ones() -> Result<(), Box<dyn std::error::Error>> {
    let thread: ThreadId = vector("thread id").parse()?;
    assert_eq!(
        state::State::new(thread).head().to_string(),
        vector("log hash 0")
    );
    assert_eq!(
        entry::no_body().to_string(),
        vector("H(L(\"sealed\")), the body hash of an entry without a body")
    );
    let token: Hash = vector("admission token").parse()?;
    assert_eq!(
        invite_token_hash(&token.0).to_string(),
        vector("token hash")
    );
    Ok(())
}

#[test]
fn only_uncompressed_points_on_the_curve_are_keys() -> Result<(), Box<dyn std::error::Error>> {
    // The curve's base point, and the prime its coordinates are taken modulo.
    let x = "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296";
    let y = "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5";
    let prime = "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff";
    // x = 5 is on the curve, so 5 + p names the same point a second way.
    let y_of_5 = "459243b9aa581806fe913bce99817ade11ca503c64d9a3c533415c083248fbcc";
    let five = format!("{:064x}", 5);
    let five_and_prime = "ffffffff00000001000000000000000000000001000000000000000000000004";
    let point = |text: String| Point::parse(&hex::decode(text).unwrap_or_default());
    assert!(point(format!("04{x}{y}")).is_some());
    assert!(point(format!("04{five}{y_of_5}")).is_some());
    for (why, text) in [
        ("compressed", format!("03{x}")),
        ("compressed, padded to 65 bytes", format!("03{x}{y}")),
        ("hybrid", format!("07{x}{y}")),
        ("off the curve", format!("04{x}{x}")),
        (
            "x at or above the prime",
            format!("04{five_and_prime}{y_of_5}"),
        ),
        ("x is the prime", format!("04{prime}{y}")),
        ("infinity", format!("04{:0128}", 0)),
        ("too long", format!("04{x}{y}00")),
        ("empty", String::new()),
    ] {
        assert!(point(text).is_none(), "{why}");
    }
    Ok(())
}
