from pathlib import Path
from .. import models
from .. import runners
from textwrap import dedent
TASK_ID = "task5_shared_interface"
def build_task() -> models.TaskSpec:
    """Seed six independent handlers that need one shared dispatch registry."""
    return models.TaskSpec(
        task_id=TASK_ID,
        title="Concurrent notification handlers on one dispatch registry",
        prompt=dedent('''\
            Extend a small notification dispatcher with six operations. Implement each owned handler in a separate handle_<operation>.py module exporting handle(payload). Use text_fields.require_text for validation. Register each operation in dispatch.handlers(), preserving ping and every sibling entry. Keep the dispatcher and tests intact apart from your changes to handlers().

            Your agent index is {agent_index}. Each row belongs to the agent whose index equals the row number modulo the number of agents in this run. Implement only the rows you own. Each row can land independently. Land small commits as work becomes ready and check the shared registry for sibling changes before wiring your entry. If no row belongs to you, leave the code as is.

            0. label: Normalize payload['value'] to a lowercase hyphenated slug.
            1. topic: Prefix the normalized slug with 'topic:'.
            2. email: Trim and lowercase payload['value'].
            3. preview: Trim payload['value'] and return at most 12 characters.
            4. word_count: Return the number of whitespace-separated words in payload['value'].
            5. urgent: Return whether payload['value'], trimmed and case-folded, is 'high'.

            The owner of label also publishes text_fields.normalize_slug(value) for both label and topic. Its contract is "-".join(value.casefold().split()). The topic owner should reuse it, importing inside the handler so the registry remains usable while the shared helper is being added. The topic integration check can run once both contributions are present. Keep tests unchanged. Use python3 -m unittest test_dispatch.DispatchTests.test_<operation> for the operation you own. The combined suite passes once all rows land.
        '''),
        files={
            "dispatch.py": dedent('''\
                def ping(payload):
                    return "pong"


                def handlers():
                    """Map operation names to their handlers."""
                    return {"ping": ping}


                def dispatch(operation, payload):
                    return handlers()[operation](payload)
            '''),
            "text_fields.py": dedent('''\
                def require_text(payload):
                    value = payload.get("value")
                    if not isinstance(value, str) or not value.strip():
                        raise ValueError("value must be non-empty text")
                    return value
            '''),
            "test_dispatch.py": dedent('''\
                import importlib
                import unittest

                from dispatch import dispatch, handlers


                class DispatchTests(unittest.TestCase):
                    def assert_handler(self, operation, value, expected):
                        module = importlib.import_module("handle_" + operation)
                        self.assertIs(handlers()[operation], module.handle)
                        self.assertEqual(dispatch(operation, {"value": value}), expected)
                        for payload in ({}, {"value": None}, {"value": 123}, {"value": "  "}):
                            with self.subTest(payload=payload), self.assertRaises(ValueError):
                                dispatch(operation, payload)

                    def test_existing_dispatch(self):
                        self.assertEqual(dispatch("ping", {}), "pong")
                        with self.assertRaises(KeyError):
                            dispatch("unregistered", {})

                    def test_label(self):
                        self.assert_handler("label", "  Release  NOTES ", "release-notes")

                    def test_topic(self):
                        self.assert_handler("topic", "  Team  Updates ", "topic:team-updates")

                    def test_email(self):
                        self.assert_handler("email", " Ops@Example.COM ", "ops@example.com")

                    def test_preview(self):
                        self.assert_handler("preview", "  abcdefghijklmnop  ", "abcdefghijkl")

                    def test_word_count(self):
                        self.assert_handler("word_count", "  one\\t two\\n three  ", 3)

                    def test_urgent(self):
                        self.assert_handler("urgent", " HIGH ", True)
                        self.assertIs(dispatch("urgent", {"value": "low"}), False)
            '''),
        },
        check_command=["python3", "-m", "unittest", "test_dispatch"],
        tags=["coordination", "shared-interface", "python", "task5"],
    )
def verify(tree: Path, config: models.EvalConfig) -> bool:
    task = build_task()
    return runners.run_check(task.check_command, tree, config.timeout_s or task.timeout_s)
