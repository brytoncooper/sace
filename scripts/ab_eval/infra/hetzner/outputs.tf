output "server_ipv4" {
  value = hcloud_server.benchmark.ipv4_address
}

output "ssh_command" {
  value = "ssh ubuntu@${hcloud_server.benchmark.ipv4_address}"
}

output "scp_results_command" {
  value = "scp ubuntu@${hcloud_server.benchmark.ipv4_address}:/home/ubuntu/sace-bench-results.tar.gz ."
}

output "destroy_reminder" {
  value = "Run tofu destroy after export. Hetzner bills powered-off servers until deletion."
}
