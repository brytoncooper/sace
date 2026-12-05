data "aws_caller_identity" "current" {}
data "aws_partition" "current" {}

data "aws_ami" "ubuntu_2404" {
  most_recent = true
  owners      = ["099720109477"]

  filter {
    name   = "name"
    values = ["ubuntu/images/hvm-ssd-gp3/ubuntu-noble-24.04-amd64-server-*"]
  }
  filter {
    name   = "architecture"
    values = ["x86_64"]
  }
  dynamic "filter" {
    for_each = var.ami_id == null ? [] : [var.ami_id]
    content {
      name   = "image-id"
      values = [filter.value]
    }
  }
}

locals {
  partition      = data.aws_partition.current.partition
  account        = data.aws_caller_identity.current.account_id
  ssm_parameters = "arn:${local.partition}:ssm:${var.aws_region}:${local.account}:parameter/${var.ssm_secret_prefix}/*"
  results_bucket = var.create_results_bucket ? aws_s3_bucket.results[0].id : var.results_bucket_name
  results_arn    = local.results_bucket == null ? null : "arn:${local.partition}:s3:::${local.results_bucket}"
  results_uri    = local.results_bucket == null ? "" : "s3://${local.results_bucket}/${var.results_prefix}"
  tags = {
    Project            = "sace-bench"
    AutoTerminateHours = tostring(var.max_runtime_hours)
    ManagedBy          = "terraform"
  }
}

resource "aws_security_group" "benchmark" {
  name_prefix = "sace-bench-"
  description = "SSM-first benchmark host"
  vpc_id      = var.vpc_id
  tags        = local.tags
}

resource "aws_vpc_security_group_ingress_rule" "ssh" {
  for_each          = var.allowed_ssh_cidrs
  security_group_id = aws_security_group.benchmark.id
  cidr_ipv4         = each.value
  ip_protocol       = "tcp"
  from_port         = 22
  to_port           = 22
}

resource "aws_vpc_security_group_egress_rule" "web" {
  for_each          = toset(["80", "443"])
  security_group_id = aws_security_group.benchmark.id
  cidr_ipv4         = "0.0.0.0/0"
  ip_protocol       = "tcp"
  from_port         = tonumber(each.value)
  to_port           = tonumber(each.value)
}

resource "aws_iam_role" "benchmark" {
  name_prefix = "sace-bench-"
  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Action    = "sts:AssumeRole"
      Principal = { Service = "ec2.amazonaws.com" }
    }]
  })
  tags = local.tags
}

resource "aws_iam_role_policy_attachment" "ssm" {
  role       = aws_iam_role.benchmark.name
  policy_arn = "arn:${local.partition}:iam::aws:policy/AmazonSSMManagedInstanceCore"
}

resource "aws_iam_role_policy" "benchmark" {
  role = aws_iam_role.benchmark.name
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = concat([
      {
        Effect   = "Allow"
        Action   = ["ssm:GetParameter", "ssm:GetParameters"]
        Resource = local.ssm_parameters
      },
      {
        # The managed SSM policy also grants parameter reads. Bound them explicitly.
        Effect      = "Deny"
        Action      = ["ssm:GetParameter", "ssm:GetParameters"]
        NotResource = local.ssm_parameters
      },
      {
        Effect   = "Deny"
        Action   = ["ssm:GetParametersByPath", "ssm:GetParameterHistory"]
        Resource = "*"
      }
      ], var.ssm_kms_key_arn == null ? [] : [{
        Effect   = "Allow"
        Action   = "kms:Decrypt"
        Resource = var.ssm_kms_key_arn
        Condition = {
          StringEquals = { "kms:ViaService" = "ssm.${var.aws_region}.${data.aws_partition.current.dns_suffix}" }
          StringLike   = { "kms:EncryptionContext:PARAMETER_ARN" = local.ssm_parameters }
        }
    }])
  })
}

resource "aws_iam_role_policy" "results" {
  count = var.create_results_bucket || var.results_bucket_name != null ? 1 : 0
  role  = aws_iam_role.benchmark.name
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Effect   = "Allow"
        Action   = "s3:PutObject"
        Resource = "${local.results_arn}/${var.results_prefix}/*"
      },
      {
        Effect   = "Allow"
        Action   = "s3:ListBucket"
        Resource = local.results_arn
        Condition = {
          StringLike = { "s3:prefix" = "${var.results_prefix}/*" }
        }
      }
    ]
  })
}

resource "aws_iam_instance_profile" "benchmark" {
  name_prefix = "sace-bench-"
  role        = aws_iam_role.benchmark.name
}

resource "aws_s3_bucket" "results" {
  count         = var.create_results_bucket ? 1 : 0
  bucket        = var.results_bucket_name
  bucket_prefix = var.results_bucket_name == null ? "sace-bench-" : null
  tags          = local.tags
}

resource "aws_s3_bucket_public_access_block" "results" {
  count                   = var.create_results_bucket ? 1 : 0
  bucket                  = aws_s3_bucket.results[0].id
  block_public_acls       = true
  ignore_public_acls      = true
  block_public_policy     = true
  restrict_public_buckets = true
}

resource "aws_s3_bucket_server_side_encryption_configuration" "results" {
  count  = var.create_results_bucket ? 1 : 0
  bucket = aws_s3_bucket.results[0].id
  rule {
    apply_server_side_encryption_by_default {
      sse_algorithm = "AES256"
    }
  }
}

resource "aws_s3_bucket_versioning" "results" {
  count  = var.create_results_bucket ? 1 : 0
  bucket = aws_s3_bucket.results[0].id
  versioning_configuration {
    status = "Enabled"
  }
}

resource "aws_s3_bucket_lifecycle_configuration" "results" {
  count      = var.create_results_bucket ? 1 : 0
  bucket     = aws_s3_bucket.results[0].id
  depends_on = [aws_s3_bucket_versioning.results]
  rule {
    id     = "expire-benchmark-results"
    status = "Enabled"
    filter {
      prefix = "${var.results_prefix}/"
    }
    expiration {
      days = var.results_retention_days
    }
    noncurrent_version_expiration {
      noncurrent_days = var.results_retention_days
    }
    abort_incomplete_multipart_upload {
      days_after_initiation = 1
    }
  }
  rule {
    id     = "remove-expired-delete-markers"
    status = "Enabled"
    filter {
      prefix = "${var.results_prefix}/"
    }
    expiration {
      expired_object_delete_marker = true
    }
  }
}

resource "aws_instance" "benchmark" {
  ami                                  = data.aws_ami.ubuntu_2404.id
  instance_type                        = var.instance_type
  subnet_id                            = var.subnet_id
  associate_public_ip_address          = var.associate_public_ip_address
  vpc_security_group_ids               = [aws_security_group.benchmark.id]
  iam_instance_profile                 = aws_iam_instance_profile.benchmark.name
  key_name                             = var.key_name
  instance_initiated_shutdown_behavior = "terminate"
  user_data_replace_on_change          = true
  tags                                 = merge(local.tags, { Name = "sace-bench" })

  metadata_options {
    http_endpoint               = "enabled"
    http_tokens                 = "required"
    http_put_response_hop_limit = 1
    http_protocol_ipv6          = "disabled"
    instance_metadata_tags      = "disabled"
  }

  root_block_device {
    volume_type           = "gp3"
    volume_size           = var.root_volume_gb
    iops                  = 3000
    throughput            = 250
    encrypted             = true
    delete_on_termination = true
  }

  dynamic "instance_market_options" {
    for_each = var.use_spot ? [1] : []
    content {
      market_type = "spot"
      spot_options {
        spot_instance_type             = "one-time"
        instance_interruption_behavior = "terminate"
      }
    }
  }

  user_data_base64 = base64gzip(templatefile("${path.module}/cloud-init.yaml.tftpl", {
    region            = var.aws_region
    secret_prefix     = var.ssm_secret_prefix
    results_uri       = local.results_uri
    git_ref           = var.sace_git_ref
    test_slots        = var.sace_test_slots
    max_runtime_hours = var.max_runtime_hours
    claude_version    = coalesce(var.claude_code_version, "-")
    mount_script      = base64encode(file("${path.module}/scripts/mount-nvme.sh"))
    sampler_script    = base64encode(file("${path.module}/scripts/sace-sys-sampler.py"))
    benchmark_script  = base64encode(file("${path.module}/scripts/run-benchmark.sh"))
  }))

  depends_on = [
    aws_iam_role_policy.benchmark,
    aws_iam_role_policy.results,
    aws_iam_role_policy_attachment.ssm,
    aws_s3_bucket_public_access_block.results,
    aws_s3_bucket_server_side_encryption_configuration.results,
    aws_vpc_security_group_egress_rule.web,
  ]
}
