resource "hcloud_firewall" "benchmark" {
  name = var.name

  rule {
    direction  = "in"
    protocol   = "tcp"
    port       = "22"
    source_ips = var.allowed_ssh_cidrs
  }

  lifecycle {
    precondition {
      condition = var.allow_public_ssh || alltrue([
        for cidr in var.allowed_ssh_cidrs : cidrnetmask(cidr) != "0.0.0.0"
      ])
      error_message = "Public SSH (0.0.0.0/0) requires allow_public_ssh = true."
    }
  }
}

resource "hcloud_server" "benchmark" {
  name         = var.name
  server_type  = var.server_type
  image        = "ubuntu-24.04"
  location     = var.location
  ssh_keys     = [tostring(var.ssh_key_id)]
  firewall_ids = [hcloud_firewall.benchmark.id]

  public_net {
    ipv4_enabled = true
    ipv6_enabled = false
  }

  user_data = templatefile("${path.module}/cloud-init.yaml.tftpl", {
    sace_git_ref      = var.sace_git_ref
    sace_test_slots   = var.sace_test_slots
    max_runtime_hours = var.max_runtime_hours
  })

  labels = {
    purpose = "sace-ab-benchmark"
  }
}
