"""T3 migrates 18 Rust callers to a shared billing policy."""

from . import fixture, rust_main

_MODULES = tuple(f"channel_{group}" for group in range(6))
_MAIN = rust_main(
    "mod billing;\n" + "".join(f"mod {module};\n" for module in _MODULES)
    + """
fn evaluate(line: &str) -> String {
    let fields: Vec<&str> = line.split_ascii_whitespace().collect();
    let [channel, units] = fields.as_slice() else { return "INVALID".into() };
    let (Ok(channel), Ok(units)) = (channel.parse::<usize>(), units.parse::<u32>())
        else { return "INVALID".into() };
    if units > 10_000 { return "INVALID".into() }
    match channel {
""" + "".join(f"        {i} => channel_{(i - 1) // 3}::charge_{i}(units).to_string(),\n"
              for i in range(1, 19))
    + '        _ => "INVALID".into(),\n    }\n}\n',
)
_BASE = {"src/main.rs": _MAIN, "src/billing.rs": """pub fn charge(units: u32, rate: u32) -> u32 {
    units * rate
}
"""}
_REF = {"src/billing.rs": """pub struct Policy {
    pub rate: u32,
    pub minimum: u32,
}

pub fn charge(units: u32, policy: Policy) -> u32 {
    if units == 0 { return 0; }
    (units * policy.rate).max(policy.minimum)
}
"""}
for group, module in enumerate(_MODULES):
    path = f"src/{module}.rs"
    _BASE[path] = "".join(
        f"pub fn charge_{i}(units: u32) -> u32 {{ crate::billing::charge(units, {i + 2}) }}\n"
        for i in range(3 * group + 1, 3 * group + 4)
    )
    _REF[path] = "".join(
        f"pub fn charge_{i}(units: u32) -> u32 {{\n"
        f"    crate::billing::charge(units, crate::billing::Policy {{ rate: {i + 2}, minimum: {i * 3 + 25} }})\n"
        "}\n"
        for i in range(3 * group + 1, 3 * group + 4)
    )

BUNDLE = fixture(
    "T3", "Shared Rust policy refactor across 18 callers", 1, ("Rust",),
    """
    Refactor billing::charge to accept a Policy with public u32 rate and
    minimum fields instead of a scalar rate. Use callers (sgp callers in
    the SACE arm) to find and migrate all 18 wrappers. Channel i keeps its
    current rate (i + 2) and has a minimum of 25 + 3*i for nonzero usage.
    Charge zero for zero usage. Keep each wrapper and the public CLI
    contract. Centralize the calculation in billing::charge.
    """, _BASE, _REF,
    """
    inputs = [f"{channel} 100" for channel in range(1, 19)] + ["1 0", "0 10", "19 1", "4 -1", ""]
    equal(invoke([binary], inputs), [str(100 * (channel + 2)) for channel in range(1, 19)]
          + ["0", "INVALID", "INVALID", "INVALID", "INVALID"])
    """,
    """
    def acceptance(binary):
        inputs = ["1 1", "18 1", "2 10000", "1 10001", "0 1", "1 NaN", "1 0", ""]
        equal(invoke([binary], inputs), ["28", "79", "40000", "INVALID", "INVALID", "INVALID", "0", "INVALID"])

    def properties(binary):
        rng = random.Random(32001)
        inputs, expected = [], []
        for _ in range(CASES):
            channel, units = rng.randrange(1, 19), rng.randrange(0, 40)
            inputs.append(f"{channel} {units}")
            expected.append(str(max(25 + 3 * channel, (channel + 2) * units) if units else 0))
        equal(invoke([binary], inputs), expected)

    def integration(binary):
        for group in range(6):
            source = Path(f"src/channel_{group}.rs").read_text(encoding="utf-8")
            equal(len(re.findall(r"\\b(?:billing::)?charge\\s*\\(", source)), 3)
        # Exercise the new public policy independently of the wrappers.
        billing = Path("src/billing.rs").resolve()
        with TemporaryDirectory() as scratch:
            probe = Path(scratch) / "probe.rs"
            literal_path = billing.as_posix().replace('"', '\\\\"')
            probe.write_text(f'#[path = "{literal_path}"] mod billing;\\n'
                             'fn main() { for (rate, minimum, units) in [(3, 31, 1), (2, 3, 7), (4, 96, 0)] {'
                             ' println!("{}", billing::charge(units, billing::Policy {rate, minimum})); }}',
                             encoding="utf-8")
            executable = str(Path(scratch) / "probe.exe")
            try:
                execute(["rustc", "--edition=2021", "-Dwarnings", "-Funsafe_code",
                         str(probe), "-o", executable])
            except subprocess.CalledProcessError as error:
                raise AssertionError("billing::charge does not accept the public Policy") from error
            equal(execute([executable]), ["31", "14", "0"])
        inputs = [f"{channel} {units}" for units in (0, 1, 2, 100) for channel in range(1, 19)]
        expected = [str(max(25 + 3 * channel, (channel + 2) * units) if units else 0)
                    for units in (0, 1, 2, 100) for channel in range(1, 19)]
        equal(invoke([binary], inputs), expected)
    """,
)
