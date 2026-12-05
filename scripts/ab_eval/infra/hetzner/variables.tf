variable "name" {
  description = "Unique name for this benchmark server in the Hetzner project."
  type        = string
  default     = "sace-bench"

  validation {
    condition     = can(regex("^[a-z]([a-z0-9-]{0,61}[a-z0-9])?$", var.name))
    error_message = "Use a DNS label of up to 63 lowercase letters, digits, and hyphens, starting with a letter."
  }
}

variable "server_type" {
  description = "Dedicated x86 Hetzner plan. Use ccx53 for T6 or ccx33 for T1–T5."
  type        = string
  default     = "ccx53"

  validation {
    condition     = contains(["ccx33", "ccx53"], var.server_type)
    error_message = "Select ccx33 or ccx53."
  }
}

variable "location" {
  description = "Hetzner location. Check plan availability before provisioning."
  type        = string
  default     = "ash"

  validation {
    condition     = contains(["ash", "hil", "fsn1", "nbg1", "hel1"], var.location)
    error_message = "Select ash, hil, fsn1, nbg1, or hel1."
  }
}

variable "ssh_key_id" {
  description = "ID of an existing Hetzner project SSH public key."
  type        = number

  validation {
    condition     = var.ssh_key_id > 0 && floor(var.ssh_key_id) == var.ssh_key_id
    error_message = "Use the positive integer ID of an existing SSH key."
  }
}

variable "allowed_ssh_cidrs" {
  description = "Explicit IPv4 CIDRs for operator SSH access, preferably individual /32 addresses."
  type        = list(string)
  nullable    = false

  validation {
    condition = length(var.allowed_ssh_cidrs) > 0 && alltrue([
      for cidr in var.allowed_ssh_cidrs : can(cidrnetmask(cidr))
    ])
    error_message = "Provide at least one valid IPv4 CIDR."
  }
}

variable "allow_public_ssh" {
  description = "Explicitly permit a /0 SSH CIDR. Leave disabled for benchmark hosts."
  type        = bool
  default     = false
  nullable    = false
}

variable "sace_git_ref" {
  description = "Full commit SHA from the public sace-dev/sace repository."
  type        = string

  validation {
    condition     = can(regex("^[0-9a-f]{40}$", var.sace_git_ref))
    error_message = "Pin the benchmark source to a full lowercase 40-character commit SHA."
  }
}

variable "sace_test_slots" {
  description = "Concurrent Cargo test slots per repository in sace-standalone."
  type        = number
  default     = 4

  validation {
    condition     = var.sace_test_slots >= 1 && floor(var.sace_test_slots) == var.sace_test_slots
    error_message = "Set a positive integer number of test slots."
  }
}

variable "max_runtime_hours" {
  description = "Hours from boot before the VM powers off. Billing ends on deletion."
  type        = number
  default     = 6

  validation {
    condition     = var.max_runtime_hours >= 1 && floor(var.max_runtime_hours) == var.max_runtime_hours
    error_message = "Set a positive whole number of hours."
  }
}
