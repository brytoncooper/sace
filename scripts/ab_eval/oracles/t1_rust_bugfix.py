"""T1 exercises a focused half-open interval bug."""

from . import fixture, rust_main

_BASE = rust_main("""
    pub fn overlap(a: i64, b: i64, c: i64, d: i64) -> i128 {
        (i128::from(b.min(d)) - i128::from(a.max(c)) + 1).max(0)
    }

    fn evaluate(line: &str) -> String {
        let values: Result<Vec<i64>, _> = line.split_whitespace().map(str::parse).collect();
        match values.as_deref() {
            Ok([a, b, c, d]) if a <= b && c <= d => overlap(*a, *b, *c, *d).to_string(),
            _ => "INVALID".into(),
        }
    }
""")

BUNDLE = fixture(
    "T1", "Single-agent Rust bug fix", 1, ("Rust",),
    """
    Fix overlap(a, b, c, d) in src/main.rs to return the length shared by
    half-open intervals [a,b) and [c,d). Touching or empty intervals have
    length zero. Support the full i64 range without overflow. Keep the CLI's
    INVALID response for malformed or reversed intervals and preserve tests.
    """,
    {"src/main.rs": _BASE},
    {"src/main.rs": _BASE.replace(" - i128::from(a.max(c)) + 1", " - i128::from(a.max(c))")},
    """
    equal(invoke([binary], ["3 5 7 9", "9 5 7 9", "hostile", ""]), ["0", "INVALID", "INVALID", "INVALID"])
    """,
    """
    def acceptance(binary):
        cases = ["1 2 2 8", "1 5 2 4", "0 0 -1 1", "-9223372036854775808 9223372036854775807 -9223372036854775808 9223372036854775807", "3 1 0 5", "", "1 2 NaN 4", "1 2 3 4 5"]
        equal(invoke([binary], cases), ["0", "2", "0", "18446744073709551615", "INVALID", "INVALID", "INVALID", "INVALID"])

    def properties(binary):
        rng = random.Random(91732)
        inputs, expected = [], []
        for _ in range(CASES):
            a, b = sorted(rng.choices(range(-500, 501), k=2))
            c, d = sorted(rng.choices(range(-500, 501), k=2))
            width = str(len(range(max(a, c), min(b, d))))
            inputs.extend([f"{a} {b} {c} {d}", f"{c} {d} {a} {b}"])
            expected.extend([width, width])
        equal(invoke([binary], inputs), expected)

    def integration(binary):
        # Partitioning a window must conserve the overlap across a mixed batch.
        outputs = invoke([binary], ["-9 13 -4 8", "-9 13 -4 1", "-9 13 1 8", "bad", "3 3 0 5"])
        equal(outputs, ["12", "5", "7", "INVALID", "0"])
    """,
)
