output "cdn_domain" {
  value       = aws_cloudfront_distribution.cdn.domain_name
  description = "The CDN's domain"
}

output "logs_bucket" {
  value     = aws_s3_bucket.logs.id
  sensitive = false
}
