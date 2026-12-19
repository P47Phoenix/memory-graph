variable "prefix" {
  type        = string
  description = "Name prefix for every resource"
}

variable "region" {
  type    = string
  default = "us-east-1"
}

variable "env" {
  type = string
}

variable "enable_cdn" {
  type    = bool
  default = true

  validation {
    condition     = var.enable_cdn != null
    error_message = "Set enable_cdn."
  }
}

variable "ports" {
  type    = list(number)
  default = [80, 443]
}
