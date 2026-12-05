"""T2 adds priority quotation through six Rust and TypeScript modules."""

from textwrap import dedent

from . import fixture, rust_main

_RUST_MAIN = rust_main("""
    mod contract;
    mod pricing;

    fn evaluate(line: &str) -> String {
        match contract::parse(line) {
            Some(quantity) => format!("OK:{}", pricing::quote(quantity)),
            None => "INVALID".into(),
        }
    }
""")
_RUST_CONTRACT = dedent("""
    pub fn parse(line: &str) -> Option<u32> {
        let mut fields = line.split_ascii_whitespace();
        let quantity = fields.next()?;
        if quantity.is_empty() || !quantity.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let quantity = quantity.parse().ok()?;
        if !(1..=1000).contains(&quantity) || fields.next().is_some() {
            return None;
        }
        Some(quantity)
    }
""").lstrip()
_RUST_PRICE = "pub fn quote(quantity: u32) -> u32 { 300 + 47 * quantity }\n"

_TS_ENTRY = dedent("""
    import { parse } from "./contract.ts";
    import { quote } from "./pricing.ts";

    export function evaluate(line: string): string {
      const quantity = parse(line);
      return quantity === null ? "INVALID" : `OK:${quote(quantity)}`;
    }
""").lstrip()
_TS_CONTRACT = dedent(r"""
    export function parse(line: string): number | null {
      const fields = line.split(/[ \t\f\r]+/).filter(Boolean);
      if (fields.length !== 1 || !/^[0-9]+$/.test(fields[0])) return null;
      const quantity = Number(fields[0]);
      return quantity >= 1 && quantity <= 1000 ? quantity : null;
    }
""").lstrip()
_TS_PRICE = "export function quote(quantity: number): number { return 300 + 47 * quantity; }\n"

_BASELINE = {
    "src/main.rs": _RUST_MAIN, "src/contract.rs": _RUST_CONTRACT, "src/pricing.rs": _RUST_PRICE,
    "web/entry.ts": _TS_ENTRY, "web/contract.ts": _TS_CONTRACT, "web/pricing.ts": _TS_PRICE,
}
_REFERENCE = {
    "src/main.rs": _RUST_MAIN.replace("Some(quantity)", "Some((quantity, priority))")
    .replace("quote(quantity)", "quote(quantity, priority)"),
    "src/contract.rs": _RUST_CONTRACT.replace("Option<u32>", "Option<(u32, bool)>")
    .replace(" || fields.next().is_some()", "")
    .replace("Some(quantity)", dedent("""
        let priority = match fields.next() {
            None => false,
            Some("priority") => true,
            Some(_) => return None,
        };
        if fields.next().is_some() {
            return None;
        }
        Some((quantity, priority))
    """).strip().replace("\n", "\n    ")),
    "src/pricing.rs": _RUST_PRICE.replace("quantity: u32", "quantity: u32, priority: bool")
    .replace("47 * quantity", "47 * quantity + if priority { 175 + 13 * quantity } else { 0 }"),
    "web/entry.ts": _TS_ENTRY.replace("quantity = parse", "request = parse")
    .replace("quantity === null", "request === null")
    .replace("quote(quantity)", "quote(request.quantity, request.priority)"),
    "web/contract.ts": _TS_CONTRACT.replace("number | null", "{ quantity: number; priority: boolean } | null")
    .replace("fields.length !== 1", '(fields.length > 2 || (fields.length === 2 && fields[1] !== "priority"))')
    .replace("? quantity : null", '? { quantity, priority: fields[1] === "priority" } : null'),
    "web/pricing.ts": _TS_PRICE.replace("quantity: number", "quantity: number, priority: boolean")
    .replace("47 * quantity", "47 * quantity + (priority ? 175 + 13 * quantity : 0)"),
}

BUNDLE = fixture(
    "T2", "Rust and TypeScript priority quote", 1, ("Rust", "TypeScript"),
    """
    Add priority quotations through both CLI stacks. Input is an ASCII decimal
    quantity from 1 to 1000, optionally followed by the lowercase word
    priority. Fields are separated by ASCII whitespace. Standard quotes cost
    300 + 47 * quantity. Priority adds 175 + 13 * quantity. Keep OK:<cents>
    and INVALID output. Thread the priority flag through the contract parser,
    pricing function and entry point in Rust and TypeScript. Preserve tests.
    """, _BASELINE, _REFERENCE,
    """
    requests = ["1", "1000", "0", "1001", "-1", "1.0", "1 unknown", ""]
    expected = ["OK:347", "OK:47300", "INVALID", "INVALID", "INVALID", "INVALID", "INVALID", "INVALID"]
    equal(invoke([binary], requests), expected)
    equal(invoke(["node", "web/run.mjs"], requests), expected)
    """,
    """
    def both(binary, inputs, expected):
        equal(invoke([binary], inputs), expected)
        equal(invoke(["node", "web/run.mjs"], inputs), expected)

    def acceptance(binary):
        both(binary, ["1 priority", "1000 priority", "001 priority", "1 PRIORITY",
                      "1 priority priority", "+1 priority", "0 priority", "", "1 priority"],
             ["OK:535", "OK:60475", "OK:535"] + ["INVALID"] * 6)

    def properties(binary):
        rng = random.Random(21239)
        inputs, expected = [], []
        for _ in range(CASES):
            quantity = rng.randint(1, 1000)
            inputs.extend((str(quantity), f"{quantity}\\tpriority"))
            expected.extend((f"OK:{300 + 47 * quantity}", f"OK:{475 + 60 * quantity}"))
        both(binary, inputs, expected)

    def integration(binary):
        inputs = ["7 priority", "", "7", "003 priority", "99 priority x", " 4\\tpriority "]
        both(binary, inputs, ["OK:895", "INVALID", "OK:629", "OK:655", "INVALID", "OK:715"])
    """,
    ts_entries=("web/entry.ts",),
)
