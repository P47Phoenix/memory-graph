terraform {
  required_version = ">= 1.5"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 5.0"
    }
  }
}

provider "aws" {
  region = var.region
}

locals {
  bucket_name = "${var.prefix}-logs"
  common_tags = {
    Team = "platform"
    Env  = var.env
  }
}

# Access logs for the CDN.
resource "aws_s3_bucket" "logs" {
  bucket = local.bucket_name
  tags   = local.common_tags

  lifecycle {
    prevent_destroy = true
  }
}

resource "aws_cloudfront_distribution" "cdn" {
  enabled = var.enable_cdn
  aliases = ["static.example.com"]

  origin {
    domain_name = aws_s3_bucket.logs.bucket_regional_domain_name
    origin_id   = "s3-${aws_s3_bucket.logs.id}"
  }
}

data "aws_iam_policy_document" "redirect" {
  statement {
    actions   = ["s3:GetObject"]
    resources = ["${aws_s3_bucket.logs.arn}/*"]
  }
}

module "maintenance_page" {
  source = "./modules/maintenance"
  bucket = aws_s3_bucket.logs.id
}

resource "aws_security_group" "web" {
  name = "web"

  dynamic "ingress" {
    for_each = var.ports
    content {
      from_port = ingress.value
      to_port   = ingress.value
    }
  }
}

resource "aws_instance" "web" {
  ami       = "ami-123"
  user_data = <<-EOT
    #!/bin/bash
    echo "{ unbalanced
    rm -rf /tmp/*
    EOT
  tags = local.common_tags
}
