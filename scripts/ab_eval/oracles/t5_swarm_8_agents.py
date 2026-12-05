"""Shared-file Rust pipeline workload and its per-agent oracle generator."""

from dataclasses import dataclass
from textwrap import dedent

from . import fixture, rust_main

MODULUS = 997
_FAMILIES = (
    ("add", "state + amount"),
    ("multiply", "state * amount"),
    ("reflect", "amount - state"),
    ("floor", "state.max(amount)"),
    ("ceiling", "state.min(amount)"),
    ("square", "state * state + amount"),
    ("distance", "(state - amount).abs()"),
    ("xor", "state ^ amount"),
)


@dataclass(frozen=True)
class Rule:
    index: int
    module: int
    name: str
    amount: int
    expression: str

    def stub(self) -> str:
        return f"pub fn rule_{self.index}(_state: i64) -> Option<i64> {{ None }}"

    def implementation(self) -> str:
        return (
            f"pub fn rule_{self.index}(state: i64) -> Option<i64> {{\n"
            f"    let amount = {self.amount};\n"
            f"    Some(({self.expression}).rem_euclid({MODULUS}))\n"
            "}"
        )

    def python_stub(self) -> str:
        return f"def wire_{self.index}(_offset: str) -> str | None:\n    return None"

    def python_implementation(self) -> str:
        return (
            f"def wire_{self.index}(offset: str) -> str | None:\n"
            "    if not re.fullmatch(r'-?[0-9]{1,2}', offset):\n"
            "        return None\n"
            f"    return f'{self.index}@{{int(offset) + {self.amount}}}'"
        )


def _rules(count: int, modules: int) -> list[Rule]:
    return [
        Rule(index, (index - 1) % modules, f"{family}-{index}", index * 7 + 3, expression)
        for index in range(1, count + 1)
        for family, expression in [_FAMILIES[(index - 1) % len(_FAMILIES)]]
    ]


def _rust_entry(rules: list[Rule], modules: int) -> str:
    return rust_main(
        "".join(f"mod group_{module};\n" for module in range(modules))
        + """
fn apply(id: usize, state: i64) -> Option<i64> {
    match id {
        0 => Some(state),
"""
        + "".join(f"        {rule.index} => group_{rule.module}::rule_{rule.index}(state),\n"
                  for rule in rules)
        + """
        _ => None,
    }
}

fn resolve(line: &str) -> Option<i64> {
    let (initial, pipeline) = line.split_once('|')?;
    let mut state = initial.parse::<i64>().ok()?;
    if !(0..997).contains(&state) { return None; }
    if pipeline.is_empty() { return Some(state); }
    for wire in pipeline.split(',') {
        let (id, offset) = match wire.split_once('@') {
            Some((id, offset)) => (id, offset.parse::<i64>().ok()?),
            None => (wire, 0),
        };
        if !(-99..=452).contains(&offset) { return None; }
        state = apply(id.parse().ok()?, (state + offset).rem_euclid(997))?;
    }
    Some(state)
}

fn evaluate(line: &str) -> String {
    resolve(line).map_or_else(|| "INVALID".into(), |state| state.to_string())
}
""",
    )


def _python_entry(rules: list[Rule]) -> str:
    return (
        "from __future__ import annotations\n\nimport re\nimport sys\n\n\n"
        "def identity(offset: str) -> str | None:\n"
        '    return "0" if offset == "0" else None\n\n\n'
        + "\n\n\n".join(rule.python_stub() for rule in rules)
        + '\n\n\nROUTES = {\n    "identity": identity,\n'
        + "".join(f'    "{rule.name}": wire_{rule.index},\n' for rule in rules)
        + dedent("""
        }

        def translate(line: str) -> str:
            initial, separator, pipeline = line.partition("|")
            if not separator or not re.fullmatch(r"[0-9]{1,3}", initial) or int(initial) >= 997:
                return "INVALID"
            if not pipeline:
                return line
            wires = []
            for stage in pipeline.split(","):
                key, separator, offset = stage.partition(":")
                factory = ROUTES.get(key)
                if not separator or factory is None:
                    return "INVALID"
                wire = factory(offset)
                if wire is None:
                    return "INVALID"
                wires.append(wire)
            return f"{initial}|{','.join(wires)}"

        if __name__ == "__main__":
            for line in sys.stdin:
                print(translate(line.rstrip("\\n")))
        """)
    )


def _hidden_checks(rules: list[Rule], polyglot: bool) -> str:
    constants = [(rule.name, rule.amount) for rule in rules]
    return f"\nRULES = {constants!r}\nPOLYGLOT = {polyglot}\n" + dedent("""
        def propose(index, value):
            name, amount = RULES[index - 1]
            family = name.split("-")[0]
            operations = {
                "add": lambda: value + amount,
                "multiply": lambda: value * amount,
                "reflect": lambda: amount - value,
                "floor": lambda: max(value, amount),
                "ceiling": lambda: min(value, amount),
                "square": lambda: value ** 2 + amount,
                "distance": lambda: abs(value - amount),
                "xor": lambda: value ^ amount,
            }
            return operations[family]() % 997

        def translate(inputs):
            return invoke([sys.executable, "-I", "-Werror", "gateway.py"], inputs)

        def assert_rules(actual, expected, alias_wires, expected_wires, per_rule):
            equal(len(actual), len(expected))
            equal(len(alias_wires), len(expected_wires))
            wrong = []
            for index, (name, _) in enumerate(RULES):
                rows = slice(index * per_rule, (index + 1) * per_rule)
                if actual[rows] != expected[rows] or alias_wires[rows] != expected_wires[rows]:
                    wrong.append(name)
            if wrong:
                raise AssertionError(f"{len(wrong)} handler(s) failed: {', '.join(wrong)}")

        def acceptance(binary):
            inputs, expected, aliases, wires = [], [], [], []
            for index, (name, amount) in enumerate(RULES, 1):
                for value in [0, 1, amount, 996]:
                    inputs.append(f"{value}|{index}")
                    expected.append(str(propose(index, value)))
                    aliases.append(f"{value}|{name}:-09")
                    wires.append(f"{value}|{index}@{amount - 9}")
            hostile = ["", "-1|1", "997|1", "3|999", "3|1,", "3|1@NaN", "3|1@453"]
            results = invoke([binary], inputs + hostile)
            equal(results[len(inputs):], ["INVALID"] * len(hostile))
            alias_results = []
            if POLYGLOT:
                hostile = ["", "997|identity:0", "0|unknown:0", "0|add-1:100",
                           "0|add-1:+0", "0|add-1:１", "0|add-1:1:add-1"]
                alias_results = translate(aliases + hostile)
                equal(alias_results[len(aliases):], ["INVALID"] * len(hostile))
            assert_rules(results[:len(inputs)], expected, alias_results[:len(aliases)],
                         wires if POLYGLOT else [], 4)

        def properties(binary):
            rng = random.Random(584942)
            inputs, expected, aliases, wires = [], [], [], []
            for index, (name, amount) in enumerate(RULES, 1):
                for _ in range(CASES):
                    value = rng.randrange(997)
                    offset = rng.randrange(-99, 100)
                    inputs.append(f"{value}|{index}@{offset}")
                    expected.append(str(propose(index, (value + offset) % 997)))
                    aliases.append(f"{value}|{name}:{offset}")
                    wires.append(f"{value}|{index}@{amount + offset}")
            actual = invoke([binary], inputs)
            alias_wires = translate(aliases) if POLYGLOT else []
            assert_rules(actual, expected, alias_wires, wires if POLYGLOT else [], CASES)

        def integration(binary):
            rng = random.Random(1019096)
            inputs, aliases, expected = [], [], []
            indexes = list(range(1, len(RULES) + 1))
            for value in [0, 1, 54, 186, 504, 996, *range(30)]:
                rng.shuffle(indexes)
                current = value
                stages, names = [], []
                for index in indexes:
                    name, amount = RULES[index - 1]
                    offset = rng.randrange(-99, 100)
                    stages.append(str(index))
                    names.append(f"{name}:{offset}")
                    shift = amount + offset if POLYGLOT else 0
                    current = propose(index, (current + shift) % 997)
                inputs.append(f"{value}|{','.join(stages)}")
                aliases.append(f"{value}|{','.join(names)}")
                expected.append(str(current))
            workload = translate(aliases) if POLYGLOT else inputs
            equal(invoke([binary], workload), expected)
    """)


def swarm_fixture(count: int, modules: int, polyglot: bool):
    rules = _rules(count, modules)
    baseline = {"src/main.rs": _rust_entry(rules, modules)}
    reference = {}
    for module in range(modules):
        group = [rule for rule in rules if rule.module == module]
        baseline[f"src/group_{module}.rs"] = "\n\n".join(rule.stub() for rule in group) + "\n"
        reference[f"src/group_{module}.rs"] = "\n\n".join(rule.implementation() for rule in group) + "\n"
    extra_prompt = ""
    if polyglot:
        baseline["gateway.py"] = _python_entry(rules)
        gateway = baseline["gateway.py"]
        for rule in rules:
            gateway = gateway.replace(rule.python_stub(), rule.python_implementation())
        reference["gateway.py"] = gateway
        extra_prompt = """
        Also implement only your wire_N function in gateway.py. Its alias is
        already registered below the functions. Accept a signed offset with
        an optional ASCII minus and one or two ASCII digits. Return None
        otherwise. Produce wire ID N and offset amount + parsed offset as
        N@offset (canonical integer text). The Rust executor adds this wire
        offset modulo 997 before applying your handler.
        """
    assignments = "\n".join(
        f"{rule.index:2d}. src/group_{rule.module}.rs :: rule_{rule.index}, alias {rule.name}, "
        f"amount {rule.amount}, expression {rule.expression}"
        for rule in rules
    )
    task_id = "T6" if polyglot else "T5"
    return fixture(
        task_id, f"{count}-agent overlapping pipeline swarm", count,
        ("Rust", "Python") if polyglot else ("Rust",),
        dedent("""
        You are agent {agent_index} (one-based). Choose your numbered row
        below and implement only its Rust handler. The handler receives state
        from 0 through 996 and returns Some of the expression reduced modulo
        997 (use Euclidean remainder). Keep its name and signature. The
        central dispatch is already wired. Every stage consumes the previous
        stage's output, and agents share source files. Preserve existing tests.
        """).strip() + "\n" + dedent(extra_prompt).strip() + "\n\n" + assignments,
        baseline, reference,
        """
        inputs = ["0|", "996|0", "50|0,0@3", "-1|", "8|999", "8|0@453", "", "8|0,"]
        equal(invoke([binary], inputs), ["0", "996", "53"] + ["INVALID"] * 5)
        """ + ("""
        equal(invoke([sys.executable, "-I", "-Werror", "gateway.py"],
                     ["33|identity:0", "35|", "35|identity:1", "35|nonsense:0"]),
              ["33|0", "35|", "INVALID", "INVALID"])
        """ if polyglot else ""),
        _hidden_checks(rules, polyglot), python_imports=("__future__", "re", "sys"),
    )


BUNDLE = swarm_fixture(8, 3, False)
