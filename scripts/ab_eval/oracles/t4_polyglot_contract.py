"""T4 extends a versioned wire contract in Rust, TypeScript, and Python."""

from textwrap import dedent

from . import fixture, rust_main

_RUST = rust_main("""
    fn evaluate(line: &str) -> String {
        let fields: Vec<&str> = line.split('|').collect();
        let ["v1", key, value] = fields.as_slice() else { return "INVALID".into() };
        if key.is_empty() || key.len() > 16 || !key.bytes().all(|b| b.is_ascii_lowercase())
            || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return "INVALID".into();
        }
        match value.parse::<u32>() {
            Ok(value) if value <= 5000 => format!("OK|{key}|{value}"),
            _ => "INVALID".into(),
        }
    }
""")
_TS = dedent("""
    export function evaluate(line: string): string {
      const fields = line.split("|");
      const [version, key, value] = fields;
      if (fields.length !== 3 || version !== "v1" || !/^[a-z]{1,16}$/.test(key)
          || !/^[0-9]+$/.test(value)) return "INVALID";
      const number = Number(value);
      return number <= 5000 ? `OK|${key}|${number}` : "INVALID";
    }
""").lstrip()
_PY = dedent("""
    import re
    import sys

    def evaluate(line: str) -> str:
        fields = line.split("|")
        if len(fields) != 3 or fields[0] != "v1":
            return "INVALID"
        _, key, value = fields
        if not re.fullmatch(r"[a-z]{1,16}", key) or not re.fullmatch(r"[0-9]+", value):
            return "INVALID"
        digits = value.lstrip("0") or "0"
        if len(digits) > 4 or int(digits) > 5000:
            return "INVALID"
        return f"OK|{key}|{int(digits)}"

    if __name__ == "__main__":
        for line in sys.stdin:
            print(evaluate(line.rstrip("\\n")))
""").lstrip()
_BASE = {"src/main.rs": _RUST, "web/entry.ts": _TS, "client.py": _PY}
_REF = {
    "src/main.rs": _RUST.replace(
        'let ["v1", key, value] = fields.as_slice() else { return "INVALID".into() };',
        dedent("""
            let (key, value, unit) = match fields.as_slice() {
                ["v1", key, value] => (key, value, None),
                ["v2", key, value, unit @ ("ms" | "s")] => (key, value, Some(unit)),
                _ => return "INVALID".into(),
            };
        """).strip().replace("\n", "\n    "),
    ).replace('Ok(value) if value <= 5000 => format!("OK|{key}|{value}"),', dedent("""
        Ok(value) if value <= 5000 => match unit {
            Some(unit) => format!("OK|{key}|{}|ms", if *unit == "s" { value * 1000 } else { value }),
            None => format!("OK|{key}|{value}"),
        },
    """).strip().replace("\n", "\n        ")),
    "web/entry.ts": _TS.replace("[version, key, value]", "[version, key, value, unit]")
    .replace('if (fields.length !== 3 || version !== "v1" ||', dedent("""
        const legacy = fields.length === 3 && version === "v1";
        const current = fields.length === 4 && version === "v2" && (unit === "ms" || unit === "s");
        if ((!legacy && !current) ||
    """).strip().replace("\n", "\n  "))
    .replace('return number <= 5000 ? `OK|${key}|${number}` : "INVALID";',
             'if (number > 5000) return "INVALID";\n'
             '  return legacy ? `OK|${key}|${number}` : `OK|${key}|${unit === "s" ? number * 1000 : number}|ms`;'),
    "client.py": _PY.replace('if len(fields) != 3 or fields[0] != "v1":', dedent("""
        legacy = len(fields) == 3 and fields[0] == "v1"
        current = len(fields) == 4 and fields[0] == "v2" and fields[3] in {"ms", "s"}
        if not (legacy or current):
    """).strip().replace("\n", "\n    "))
    .replace("_, key, value = fields", "_, key, value = fields[:3]")
    .replace('return f"OK|{key}|{int(digits)}"', dedent("""
        if legacy:
            return f"OK|{key}|{int(digits)}"
        milliseconds = int(digits) * (1000 if fields[3] == "s" else 1)
        return f"OK|{key}|{milliseconds}|ms"
    """).strip().replace("\n", "\n    ")),
}

BUNDLE = fixture(
    "T4", "Versioned duration contract across three languages", 1, ("Rust", "TypeScript", "Python"),
    """
    Keep the v1|key|value format and its OK|key|value output. Add
    v2|key|value|unit where unit is exactly ms or s. Normalize v2 output to
    OK|key|milliseconds|ms. Keys contain 1–16 lowercase ASCII letters.
    Values are nonempty ASCII decimals from 0 to 5000, including leading
    zeroes. Report INVALID for malformed fields, unknown versions or units,
    and extra fields. Update the Rust, TypeScript and Python entry points.
    """, _BASE, _REF,
    """
    inputs = ["v1|clock|0005", "v1|clock|5000", "v1||1", "v1|a|5001", "garbage"]
    for command in ([binary], ["node", "web/run.mjs"], [sys.executable, "-Werror", "client.py"]):
        equal(invoke(command, inputs), ["OK|clock|5", "OK|clock|5000"] + ["INVALID"] * 3)
    """,
    """
    def clients(binary):
        return [[binary], ["node", "web/run.mjs"], [sys.executable, "-Werror", "client.py"]]

    def acceptance(binary):
        inputs = ["v2|a|0003|s", "v2|abcdefghijklmnop|5000|s", "v2|a|0|ms",
                  "v2|a|5001|ms", "v2|a|5|min", "v2|a|5|ms|", "v2|é|5|s",
                  "v2|a|１２|s", "v2|a|5|", "v9|a|5|s", "", "v2|a|" + "0" * 5000 + "3|ms"]
        for command in clients(binary):
            equal(invoke(command, inputs), ["OK|a|3000|ms", "OK|abcdefghijklmnop|5000000|ms",
                                          "OK|a|0|ms"] + ["INVALID"] * 8 + ["OK|a|3|ms"])

    def properties(binary):
        rng = random.Random(43221)
        inputs, expected = [], []
        for _ in range(CASES):
            key = "".join(rng.choices("abcdefghijklmnopqrstuvwxyz", k=rng.randint(1, 16)))
            number = rng.randint(0, 5000)
            unit = rng.choice(["ms", "s"])
            inputs.append(f"v2|{key}|{number:06}|{unit}")
            expected.append(f"OK|{key}|{number * (1000 if unit == 's' else 1)}|ms")
        for command in clients(binary):
            equal(invoke(command, inputs), expected)

    def integration(binary):
        inputs = ["v2|timer|4|s", "v1|timer|4", "v3|timer|4|s", "v2|timer|4000|ms"]
        for producer in clients(binary):
            outputs = invoke(producer, inputs)
            equal(outputs, ["OK|timer|4000|ms", "OK|timer|4", "INVALID", "OK|timer|4000|ms"])
            handoff = [row.replace("OK|", "v2|", 1) for row in (outputs[0], outputs[-1])]
            for consumer in clients(binary):
                equal(invoke(consumer, handoff), ["OK|timer|4000|ms"] * 2)
    """,
    ts_entries=("web/entry.ts",), python_imports=("re", "sys"),
)
