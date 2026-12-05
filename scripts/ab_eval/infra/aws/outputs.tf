output "instance_id" {
  value = aws_instance.benchmark.id
}

output "ami_id" {
  value = aws_instance.benchmark.ami
}

output "ssm_command" {
  value = "aws ssm start-session --region ${var.aws_region} --target ${aws_instance.benchmark.id}"
}

output "results_uri" {
  value = local.results_uri == "" ? null : local.results_uri
}
