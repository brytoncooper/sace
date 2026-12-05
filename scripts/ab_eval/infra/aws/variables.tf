variable "aws_region" {
  type    = string
  default = "us-east-1"
  validation {
    condition     = can(regex("^[a-z]{2}(-[a-z0-9]+)+-[0-9]+$", var.aws_region))
    error_message = "Provide an AWS region identifier."
  }
}

variable "vpc_id" {
  type = string
}

variable "subnet_id" {
  type = string
}

variable "associate_public_ip_address" {
  description = "Use false in a subnet with NAT or equivalent HTTPS egress."
  type        = bool
  default     = true
}

variable "instance_type" {
  description = "Use x86_64 Nitro instances. c6id.4xlarge for T1–T5, c6id.8xlarge for T6, c7i.8xlarge for EBS-only T6."
  type        = string
  default     = "c6id.8xlarge"
}

variable "ami_id" {
  description = "Optional Canonical Ubuntu 24.04 x86_64 AMI ID for exact replay."
  type        = string
  default     = null
}

variable "use_spot" {
  type    = bool
  default = false
}

variable "root_volume_gb" {
  type    = number
  default = 200
  validation {
    condition     = var.root_volume_gb >= 32 && floor(var.root_volume_gb) == var.root_volume_gb
    error_message = "Use an integer of at least 32 GiB."
  }
}

variable "allowed_ssh_cidrs" {
  type    = set(string)
  default = []
  validation {
    condition = alltrue([
      for cidr in var.allowed_ssh_cidrs : try(cidrnetmask(cidr) != "0.0.0.0", false)
    ])
    error_message = "SSH requires valid, non-world IPv4 CIDRs."
  }
}

variable "key_name" {
  type    = string
  default = null
}

variable "ssm_secret_prefix" {
  type    = string
  default = "sace-bench/secrets"
  validation {
    condition     = can(regex("^[A-Za-z0-9_.-]+(/[A-Za-z0-9_.-]+)*$", var.ssm_secret_prefix))
    error_message = "Use a slash-separated Parameter Store prefix without leading or trailing slashes."
  }
}

variable "ssm_kms_key_arn" {
  description = "Customer-managed KMS key ARN for SecureString parameters. Null uses the default SSM key."
  type        = string
  default     = null
}

variable "create_results_bucket" {
  type    = bool
  default = true
}

variable "results_bucket_name" {
  description = "Optional exact bucket name. When creation is disabled, null disables export."
  type        = string
  default     = null
  validation {
    condition     = var.results_bucket_name == null ? true : can(regex("^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$", var.results_bucket_name))
    error_message = "Provide a valid S3 bucket name."
  }
}

variable "results_prefix" {
  type    = string
  default = "benchmarks"
  validation {
    condition     = can(regex("^[A-Za-z0-9_-]+(/[A-Za-z0-9_-]+)*$", var.results_prefix))
    error_message = "Use a slash-separated results prefix without leading or trailing slashes."
  }
}

variable "results_retention_days" {
  type    = number
  default = 30
  validation {
    condition     = var.results_retention_days >= 1 && floor(var.results_retention_days) == var.results_retention_days
    error_message = "Retention must be a positive integer."
  }
}

variable "max_runtime_hours" {
  type    = number
  default = 6
  validation {
    condition     = var.max_runtime_hours >= 1 && var.max_runtime_hours <= 48 && floor(var.max_runtime_hours) == var.max_runtime_hours
    error_message = "Runtime must be an integer from 1 to 48 hours."
  }
}

variable "sace_git_ref" {
  description = "Upstream Git ref. Set a full commit SHA for a reproducible run."
  type        = string
  default     = "main"
  validation {
    condition     = can(regex("^[A-Za-z0-9][A-Za-z0-9._/-]*$", var.sace_git_ref))
    error_message = "Use a Git branch, tag, or commit SHA."
  }
}

variable "sace_test_slots" {
  type    = number
  default = 8
  validation {
    condition     = var.sace_test_slots >= 1 && var.sace_test_slots <= 64 && floor(var.sace_test_slots) == var.sace_test_slots
    error_message = "Test slots must be an integer from 1 to 64."
  }
}

variable "claude_code_version" {
  description = "Optional exact Claude Code npm version to install for an isolated harness."
  type        = string
  default     = null
  validation {
    condition     = var.claude_code_version == null ? true : can(regex("^[0-9]+\\.[0-9]+\\.[0-9]+$", var.claude_code_version))
    error_message = "Use an exact numeric npm version."
  }
}
