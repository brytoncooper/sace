"""Offline checks for the Hetzner benchmark infrastructure (stdlib + PyYAML or Ruby)."""

import json
import re
import shutil
import subprocess
import unittest
from pathlib import Path


STACK = Path(__file__).resolve().parent
SAMPLE_VALUES = {
    "sace_git_ref": "0123456789abcdef0123456789abcdef01234567",
    "sace_test_slots": "8",
    "max_runtime_hours": "6",
}


def read_text(filename: str) -> str:
    return (STACK / filename).read_text(encoding="utf-8")


def parse_yaml(rendered: str) -> dict:
    try:
        import yaml  # type: ignore[import-not-found]
    except ImportError:
        if not shutil.which("ruby"):
            raise RuntimeError("Install Ruby or PyYAML to parse cloud-init YAML") from None
        command = "print JSON.generate(YAML.safe_load(STDIN.read))"
        output = subprocess.check_output(
            ["ruby", "-ryaml", "-rjson", "-e", command],
            input=rendered,
            text=True,
        )
        return json.loads(output)
    return yaml.safe_load(rendered)


def extract_block(text: str, header_pattern: str) -> str:
    match = re.search(header_pattern, text, flags=re.MULTILINE)
    if not match:
        raise AssertionError(f"missing HCL block matching {header_pattern!r}")
    start = text.index("{", match.start())
    depth = 0
    for idx in range(start, len(text)):
        ch = text[idx]
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return text[start : idx + 1]
    raise AssertionError(f"unterminated HCL block matching {header_pattern!r}")


def render_cloud_init(test: unittest.TestCase) -> dict:
    template = read_text("cloud-init.yaml.tftpl")
    rendered = re.sub(r"\$\{([a-z_]+)\}", lambda match: SAMPLE_VALUES[match[1]], template)
    test.assertNotIn("${", rendered)
    test.assertNotIn("%{", rendered)
    return parse_yaml(rendered)


def check_bash(test: unittest.TestCase, content: str) -> None:
    result = subprocess.run(
        ["bash", "-n"],
        input=content,
        text=True,
        capture_output=True,
        check=False,
    )
    test.assertEqual(result.returncode, 0, result.stderr)


class HetznerIacTests(unittest.TestCase):
    def test_hcl_structure_and_defaults(self) -> None:
        tf_files = {path.name for path in STACK.glob("*.tf")}
        self.assertEqual(tf_files, {"versions.tf", "variables.tf", "main.tf", "outputs.tf"})

        versions = read_text("versions.tf")
        self.assertRegex(versions, r'source\s*=\s*"hetznercloud/hcloud"')
        self.assertRegex(versions, r'version\s*=\s*"~>\s*1\.49"')

        variables_text = read_text("variables.tf")
        declared_vars = set(re.findall(r'^variable\s+"([^"]+)"\s*\{', variables_text, re.MULTILINE))
        example_text = read_text("terraform.tfvars.example")
        example_vars = set(re.findall(r'^([a-z_]+)\s*=', example_text, re.MULTILINE))
        self.assertLessEqual(example_vars, declared_vars)

        self.assertRegex(extract_block(variables_text, r'^variable\s+"server_type"\s*\{'), r'default\s*=\s*"ccx53"')
        self.assertRegex(extract_block(variables_text, r'^variable\s+"max_runtime_hours"\s*\{'), r'default\s*=\s*6\b')
        self.assertNotRegex(extract_block(variables_text, r'^variable\s+"allowed_ssh_cidrs"\s*\{'), r'\bdefault\s*=')
        self.assertRegex(extract_block(variables_text, r'^variable\s+"allow_public_ssh"\s*\{'), r'default\s*=\s*false\b')
        self.assertNotIn("0.0.0.0/0", example_text)

        outputs = set(re.findall(r'^output\s+"([^"]+)"\s*\{', read_text("outputs.tf"), re.MULTILINE))
        self.assertEqual(
            outputs,
            {"server_ipv4", "ssh_command", "scp_results_command", "destroy_reminder"},
        )

    def test_only_ssh_ingress_and_secret_free_template_inputs(self) -> None:
        main_text = read_text("main.tf")
        firewall = extract_block(main_text, r'^resource\s+"hcloud_firewall"\s+"benchmark"\s*\{')
        rules = re.findall(r'\brule\s*\{', firewall)
        self.assertEqual(len(rules), 1)
        rule = extract_block(firewall, r'\brule\s*\{')
        self.assertRegex(rule, r'direction\s*=\s*"in"')
        self.assertRegex(rule, r'protocol\s*=\s*"tcp"')
        self.assertRegex(rule, r'port\s*=\s*"22"')
        self.assertRegex(rule, r'source_ips\s*=\s*var\.allowed_ssh_cidrs\b')

        precondition = extract_block(firewall, r'\bprecondition\s*\{')
        self.assertIn("var.allow_public_ssh", precondition)
        self.assertRegex(precondition, r'cidrnetmask\(cidr\)\s*!=\s*"0\.0\.0\.0"')

        server = extract_block(main_text, r'^resource\s+"hcloud_server"\s+"benchmark"\s*\{')
        self.assertRegex(server, r'firewall_ids\s*=\s*\[hcloud_firewall\.benchmark\.id\]')
        self.assertRegex(server, r'image\s*=\s*"ubuntu-24\.04"')
        public_net = extract_block(server, r'\bpublic_net\s*\{')
        self.assertRegex(public_net, r'ipv4_enabled\s*=\s*true\b')
        self.assertRegex(public_net, r'ipv6_enabled\s*=\s*false\b')
        self.assertIn("cloud-init.yaml.tftpl", server)

        template_call = server.split("cloud-init.yaml.tftpl", 1)[1].split("})", 1)[0]
        self.assertEqual(set(re.findall(r"var\.(\w+)", template_call)), set(SAMPLE_VALUES))

        for path in [
            *STACK.glob("*.tf"),
            STACK / "terraform.tfvars.example",
            STACK / "cloud-init.yaml.tftpl",
        ]:
            self.assertNotRegex(
                path.read_text(encoding="utf-8").lower(),
                r"anthropic_api_key|openai_api_key|hcloud_token\s*=",
            )

    def test_cloud_init_isolation_and_services(self) -> None:
        cloud_init = render_cloud_init(self)
        users = {user["name"]: user for user in cloud_init["users"] if isinstance(user, dict)}
        self.assertEqual(set(users), {"bench-runner", "bench-agent"})
        for user in users.values():
            self.assertTrue(user["lock_passwd"])
            self.assertNotIn("sudo", user)
            self.assertNotIn("groups", user)
        self.assertFalse(cloud_init["ssh_pwauth"])

        files = {entry["path"]: entry["content"] for entry in cloud_init["write_files"]}
        self.assertIn(
            "d /run/sace-bench 0700 bench-runner bench-runner",
            files["/etc/tmpfiles.d/sace-bench.conf"],
        )
        bootstrap = files["/usr/local/sbin/sace-bench-bootstrap"]
        self.assertNotIn("packages", cloud_init)
        self.assertLess(
            bootstrap.index("enable --now sace-bench-poweroff.timer"),
            bootstrap.index("apt-get update"),
        )
        self.assertIn("/opt/sace-bench/bin/$tool", bootstrap)
        self.assertIn('export RUSTUP_HOME=/opt/sace-bench/rustup', bootstrap)
        self.assertIn('exec /opt/sace-bench/bin/%s "$@"', bootstrap)
        self.assertIn(
            "-m 0700 -o bench-runner -g bench-runner /opt/sace-bench/{oracles,results}",
            bootstrap,
        )
        self.assertIn("-m 0700 -o bench-agent -g bench-agent /opt/sace-bench/work", bootstrap)
        self.assertIn(SAMPLE_VALUES["sace_git_ref"], bootstrap)

        server = files["/etc/systemd/system/sace-standalone.service"]
        for line in ("DynamicUser=yes", "--bind 127.0.0.1:7878", "--test-slots 8", "MemoryMax=infinity"):
            self.assertIn(line, server)
        self.assertIn("OnUnitActiveSec=15s", files["/etc/systemd/system/sace-bench-sample.timer"])
        self.assertIn("OnBootSec=6h", files["/etc/systemd/system/sace-bench-poweroff.timer"])
        shutdown = files["/etc/systemd/system/sace-bench-poweroff.service"]
        self.assertIn("systemctl --no-block poweroff", shutdown)
        self.assertIn("still bills", shutdown)

    def test_embedded_scripts_parse(self) -> None:
        files = {entry["path"]: entry["content"] for entry in render_cloud_init(self)["write_files"]}
        check_bash(self, files["/usr/local/sbin/sace-bench-bootstrap"])
        check_bash(self, files["/etc/profile.d/sace-bench-rust.sh"])
        path = "/usr/local/libexec/sace-bench-sample"
        compile(files[path], path, "exec")

    def test_runbook_orders_preflight_export_and_teardown(self) -> None:
        runbook = read_text("RUNBOOK.md")
        commands = (
            "export HCLOUD_TOKEN",
            "tofu apply",
            "/run/sace-bench/secrets.env",
            "python3 -m ab_eval.oracles.preflight",
            'scp "ubuntu@$host:',
            "\ntofu destroy",
        )
        offsets = [runbook.index(command) for command in commands]
        self.assertEqual(offsets, sorted(offsets))
        for requirement in ("F2P", "P2P", "continues billing powered-off servers", "SHA-256"):
            self.assertIn(requirement, runbook)
        for snippet in re.findall(r"```bash\n(.*?)```", runbook, flags=re.DOTALL):
            check_bash(self, snippet)


if __name__ == "__main__":
    unittest.main()
