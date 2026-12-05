# Benchmark hosts

| | AWS On-Demand | Hetzner Cloud |
| --- | --- | --- |
| Scenario | Default for the benchmark using AWS-managed access and export | Lower-cost dedicated-vCPU option for controlled single-host runs |
| Instance | The AWS stack defaults to `c6id.8xlarge` with 32 vCPU, 64 GiB RAM and 1,900 GB local NVMe. The plan names `c7id.8xlarge`, which is absent from the EC2 catalog. | `ccx53` for T6 with 32 dedicated AMD EPYC vCPU, 128 GiB RAM and 600 GB NVMe. `ccx33` has 8 dedicated vCPU and 32 GiB RAM for T1–T5. |
| Access | SSM Session Manager, zero inbound SSH | SSH only from explicit CIDRs |
| Results | S3 export | SCP export |
| Runtime limit | Auto-terminate | Auto-poweroff. Run `tofu destroy` to end billing. |
| Setup | [AWS stack](aws/) | [Hetzner runbook](hetzner/RUNBOOK.md) |

Check type availability and total hourly cost in the target region, including
storage, IPv4 and transfer. Run both tracks of a pair on the same pinned host
configuration. Report the actual instance type with the results and treat
cross-provider timings as separate runs.
[AWS instance catalog](https://docs.aws.amazon.com/ec2/latest/instancetypes/co.html) ·
[Hetzner dedicated plans](https://www.hetzner.com/cloud/general-purpose/) ·
[Hetzner billing](https://docs.hetzner.com/cloud/general/locations/#what-about-billing)

## Oracle gate

`bench-runner` owns the mode-0700 held-out oracle and trusted results
directories. Both tracks' coding agents run as `bench-agent`, with no sudo
access and no read access to the oracles or the runner's credential file. Keep
held-out inputs and reference solutions out of agent-visible fixtures, source,
logs and prompts.

Run the mandatory F2P/P2P pre-flight on the exact baseline and trusted reference
before launching either track. F2P must fail on baseline and pass on reference.
P2P must pass on both. If either check fails, stop before spending model tokens.
Include the pinned commit, instance type, oracle SHA-256 checksums, gate
results and resource samples with the scorecard and results JSON.
