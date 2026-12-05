# Hetzner Cloud benchmark runbook

Use `ccx53` for the T6 50-agent swarm and `ccx33` for T1–T5. Ubuntu 24.04
uses the server's NVMe-backed primary disk directly for benchmark work.
Choose `ash`, `hil`, `fsn1`, `nbg1`, or `hel1` based on plan availability.
Record the OpenTofu lock file, tool versions, and non-secret input values for
repeat runs. Keep the benchmark output and IaC state in separate locations.
The default shutdown timer powers off the host six hours after boot. Hetzner
continues billing powered-off servers until deletion. The VM carries no cloud
API token for self-deletion. [Hetzner billing](https://docs.hetzner.com/cloud/general/locations/#what-about-billing)

## 1. Provision

Create a project API token and register your SSH public key in the same project.
Use a unique server name and keep a separate state directory per active run.

```bash
cd scripts/ab_eval/infra/hetzner
cp terraform.tfvars.example terraform.tfvars
# Set the SSH key ID, your public egress /32 and the full SACE commit SHA.
# Load HCLOUD_TOKEN from your local secret store without echoing its value.
export HCLOUD_TOKEN
tofu init
tofu plan
tofu apply
host=$(tofu output -raw server_ipv4)
ssh "ubuntu@$host" 'sudo cloud-init status --wait &&
  sudo systemctl is-active sace-standalone.service sace-bench-sample.timer sace-bench-poweroff.timer'
```

Verify the SSH host key on first connection. If bootstrap fails, inspect
`sudo journalctl -u cloud-final -u sace-standalone` and
`sudo tail -n 100 /var/log/cloud-init-output.log` over SSH. Agent jobs should
use a pinned client and model. Provision them separately before running the gate.

## 2. Upload ephemeral credentials and held-out inputs

Load just the required model API credential into a local mode-0600 file from
your secret store. Use `NAME=value` lines for `ANTHROPIC_API_KEY` or
`OPENAI_API_KEY`. Keep credential values out of Terraform inputs, state,
`user_data`, history and logs. Upload through SSH standard input so there is
no staging copy on the VM's persistent disk.

```bash
ssh "ubuntu@$host" 'sudo -u bench-runner sh -c '"'"'
  set -eu
  umask 077
  tmp=$(mktemp /run/sace-bench/secrets.XXXXXX)
  trap "rm -f -- \"$tmp\"" EXIT
  cat > "$tmp"
  test -s "$tmp"
  mv -f "$tmp" /run/sace-bench/secrets.env
'"'"'' < /path/to/secrets.env
```

`/run` is tmpfs. Re-upload after reboot. Copy the private oracle bundle into
`/opt/sace-bench/oracles` as `bench-runner`. Check the boundary over SSH:

```bash
sudo -u bench-runner test -r /run/sace-bench/secrets.env
sudo -u bench-agent test ! -r /run/sace-bench/secrets.env
sudo -u bench-agent test ! -x /opt/sace-bench/oracles
sudo -u bench-agent test ! -x /opt/sace-bench/results
```

Run those checks together with `set -e` and stop if a check fails. Keep the
trusted harness checkout and reference in the runner's private tree. Put
only agent-facing inputs under `/opt/sace-bench/work`.

## 3. Pre-flight and run

From the trusted harness checkout, confirm the pre-flight CLI for the pinned
revision and run it as `bench-runner` with the private oracle bundle and the
trusted baseline and reference inputs. The Python package is under `scripts`.

```bash
sudo -u bench-runner env \
  PYTHONPATH=/path/to/trusted/sace/scripts \
  SACE_ORACLE_DIR=/opt/sace-bench/oracles \
  python3 -m ab_eval.oracles.preflight
```

Save the pre-flight report in the runner's results directory. Require F2P
failure on baseline and success on reference, plus P2P success on both.
Abort on any mismatch or missing verdict. Use the same verified inputs in
both tracks.

Use the pinned harness revision's oracle-aware entry point for scored runs.
From its checkout, inspect `python3 scripts/ab_agent_eval.py --help` for the
track and task names and runner options. Select both tracks, the paired task
set, the same client/model and `--agents 50` for T6. Both agent launch paths
must drop to `bench-agent` before running candidate-controlled commands.
Fail closed if the installed harness cannot launch under a separate UID or
coordinate scoring with the runner. Never run the legacy same-UID harness as
`bench-runner` with live agents.

A split-phase launcher can use root's systemd manager to read the credential
file and pass the selected model credential to a process running as
`bench-agent` via `User=bench-agent`, `NoNewPrivileges=yes` and
`EnvironmentFile=/run/sace-bench/secrets.env`. The file stays private, but the
process can read its own environment. Use a scoped benchmark credential and
avoid exporting raw process environments. Keep oracle scoring and output
collection in the trusted phase.

Record the scorecard, results JSON, actual server type and oracle SHA-256
checksums in `/opt/sace-bench/results`. The host sampler appends resource
counters to `sys.jsonl`. The loopback SACE service starts with an empty
registry and no bearer tokens. If using it instead of a harness-managed
server, register the task repo and mint scoped credentials before the run.

## 4. Export and destroy

From the SSH session, stop the sampler and package the trusted results:

```bash
sudo systemctl stop sace-bench-sample.timer sace-bench-sample.service
sudo -u bench-runner rm -f /run/sace-bench/secrets.env
umask 077
sudo -u bench-runner tar -C /opt/sace-bench/results -czf - . \
  > /home/ubuntu/sace-bench-results.tar.gz
```

On the operator workstation:

```bash
scp "ubuntu@$host:/home/ubuntu/sace-bench-results.tar.gz" .
tar -tzf sace-bench-results.tar.gz
tofu destroy
tofu state list
unset HCLOUD_TOKEN
```

Confirm the archive contains the expected artifacts and the server is gone.
If the safety timer powers off the host first, briefly power it on to recover
the results, then destroy it. Destroy failed and abandoned runs too.

## Offline verification

Install `PyYAML` and `python-hcl2>=8.2,<9` in your test environment. From the
repository root, run:

```bash
python3 -m unittest scripts/ab_eval/infra/hetzner/test_hetzner_iac.py -v
```
