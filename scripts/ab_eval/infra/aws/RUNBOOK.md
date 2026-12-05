# EC2 benchmark runbook

Use a dedicated AWS account or VPC with a subnet that can reach Ubuntu mirrors, GitHub, package registries, SSM, S3, and the model provider. Private subnets need NAT or equivalent egress. A public IP enables outbound access through an internet gateway. The security group opens no inbound ports by default. Run the commands from this directory unless noted. Substitute `terraform` for `tofu` if needed.

| Workload | x86_64 instance | vCPU / GiB | Scratch | us-east-1 Linux On-Demand estimate |
|---|---|---:|---|---:|
| T1–T5 | `c6id.4xlarge` | 16 / 32 | 950 GB NVMe | $0.8064/h |
| T6 | `c6id.8xlarge` | 32 / 64 | 1.9 TB NVMe | $1.6128/h |
| T6, EBS only | `c7i.8xlarge` | 32 / 64 | gp3 root | $1.4280/h |

AWS lists C6id for local NVMe and C7i for EBS-backed storage. Estimate compute, EBS, IPv4 or NAT, transfer, S3 and model charges separately. Six hours of default compute is about $9.68. Spot can interrupt a run and lose scratch data. [AWS C6i specifications](https://aws.amazon.com/ec2/instance-types/c6i/) · [AWS C7i specifications](https://aws.amazon.com/ec2/instance-types/c7i/) · [EC2 On-Demand pricing](https://aws.amazon.com/ec2/pricing/on-demand/) · [N. Virginia rate reference](https://instances.usage.ai/aws/ec2/region/us-east-1/)

## 1. Provision

Use a full upstream commit SHA for `sace_git_ref` and optionally supply `ami_id` to replay a prior run. Retain the provider lockfile alongside the run configuration. AWS CLI v2, Ubuntu packages, and the Node 24 patch release are resolved at boot. Record the bundle's provenance before comparing runs.

```bash
cp terraform.tfvars.example terraform.tfvars
${EDITOR:-vi} terraform.tfvars
```

For a paid Claude run, create the Anthropic SecureString outside Terraform. Run this example in Bash on a trusted operator machine. Change the prefix and region to match Terraform. An optional OpenAI credential follows the same procedure under `OPENAI_API_KEY`. If you use a customer KMS key, add `--key-id "$KMS_KEY_ARN"` to the command and set `ssm_kms_key_arn`.

```bash
(
  set +x
  read -rsp 'Anthropic API key: ' key; printf '\n'
  printf '%s' "$key" | jq -Rs --arg name /sace-bench/secrets/ANTHROPIC_API_KEY \
    '{Name:$name,Type:"SecureString",Value:.}' |
    aws ssm put-parameter --region us-east-1 --cli-input-json file:///dev/stdin
)
```

```bash
tofu init && tofu apply
```

## 2. Connect and verify

```bash
eval "$(tofu output -raw ssm_command)"
```

In Session Manager, invoke the following commands using an administrator account. The boot timer starts before package installation. Its original deadline survives a guest reboot. Retain the instance ID and arrange an external AWS termination deadline if you need a hard cost ceiling even when the OS hangs or cloud-init fails.

```bash
sudo cloud-init status --wait
sudo systemctl list-timers sace-bench-autoshutdown.timer
findmnt -T /opt/sace-bench
sudo stat -c '%U:%G %a %n' /opt/sace-bench/{oracles,results,work}
sudo -u bench-agent test ! -x /opt/sace-bench/oracles
sudo -u bench-agent test ! -r /opt/sace-bench/work/sace.token
sudo -u bench-server test ! -x /opt/sace-bench/oracles
sudo nft list table inet sace_bench
sudo ss -ltnp 'sport = :8443'
sudo cat /opt/sace-bench/results/signing.pub
sudo run-benchmark --dry-run
```

Verify the EC2 console shows required IMDSv2, encrypted root storage, zero inbound rules unless SSH was explicitly configured, and terminate on guest shutdown. Pin the public key from SSM before accepting a downloaded signature.

## 3. Run

Boot provisions services only. Use a transient systemd service so the deadline can stop its entire process tree before final export.

```bash
sudo systemd-run --unit=sace-bench-run --wait --collect \
  /usr/local/sbin/run-benchmark --runner mock --tasks task1 --agents 2
sudo journalctl -u sace-bench-run.service -n 100
```

Omit `--tasks` for all tasks exposed by the pinned harness. The manifest in a mock bundle can be empty. It accompanies a synthetic scorecard. Dry run lists selection and checks the host boundary without retrieving credentials or launching either benchmark track.

The paid path requires `scripts/ab_eval/oracles/preflight.py` and the trusted `scripts/ab_eval/oracles/aws_runner.py` entry point from Wave 5. The legacy harness runs child processes under its own Linux identity. The wrapper fails before retrieving credentials if either entry point is missing.

The adapter contract passes `--runner claude`, `--out-dir`, and the task/model/agent options to the trusted coordinator, with `SACE_ORACLE_DIR`, `SACE_SECRET_DIR`, `SACE_RUNNER_USER`, `SACE_AGENT_USER`, `SACE_TOKEN_FILE`, and `SACE_URL` in its environment. It must start model-driven and candidate code as `bench-agent` or an equivalently restricted principal, execute private grading as `bench-runner`, keep privileged tokens and provider credentials outside candidate processes, and write one runner-readable `<out-dir>/<run-id>/{results.json,report.md}`. A provider credential broker and sandboxed candidate test execution are part of that adapter. Root starts the trusted coordinator so it can create the isolated subprocesses. Review the pinned adapter before enabling this path.

After staging the approved oracle bundle into `/opt/sace-bench/oracles` as `bench-runner` with directories mode 0700 and files mode 0600, verify the task IDs via dry run. Then run a single task, omit `--tasks` for the whole T1–T6 registry, or select `--tasks task6 --agents 50` for T6 when the pinned registry includes it.

```bash
sudo run-benchmark --dry-run --runner claude --tasks task1
sudo systemd-run --unit=sace-bench-run --wait --collect \
  /usr/local/sbin/run-benchmark --runner claude --tasks task1 --agents 4
```

## 4. Retrieve and tear down

On the operator machine, download and verify the bundle. Use the key captured from SSM. Artifact signatures cover the scorecard, JSON, oracle SHA-256 manifest, provenance, and telemetry snapshot via `bundle.sha256`. They use a per-host Ed25519 key.

```bash
aws s3 sync "$(tofu output -raw results_uri)/" ./bench-results/
cd ./bench-results/MACHINE_ID/RUN_ID
openssl pkeyutl -verify -rawin -pubin -inkey /path/to/pinned-signing.pub \
  -in bundle.sha256 -sigfile bundle.sig
sha256sum -c bundle.sha256
```

The shutdown timer attempts a bounded final S3 export. If export is disabled, copy artifacts through your approved SSM transfer channel before the deadline. For a bring-your-own bucket, provision private access, SSE-S3, versioning, and expiration on the benchmark prefix. The stack-created versioned bucket intentionally resists deletion while it contains object versions or delete markers. Download and retain important results before emptying it, or use a separate retained bucket.

```bash
# Back in the Terraform directory, after preserving artifacts and emptying any managed bucket.
tofu destroy
```
