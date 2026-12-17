# The bucket the storage instances of an `--a2` fleet keep payloads in, which every host reads
# over HTTPS through the fleet's S3 gateway endpoint, and the instance profile they write it with.
# Every fleet has them; one without `--a2` leaves the bucket empty. The objects expire after a
# day, so a bucket whose fleet was never destroyed costs nothing until a sweep deletes it. A route
# table takes one endpoint per service, so `aws-bench` refuses a default VPC that has one already.

resource "aws_s3_bucket" "payloads" {
  bucket_prefix = "espresso-bench-"
  force_destroy = true
}

resource "aws_s3_bucket_lifecycle_configuration" "payloads" {
  bucket = aws_s3_bucket.payloads.id

  rule {
    id     = "expire"
    status = "Enabled"
    filter {}

    expiration {
      days = 1
    }
  }
}

data "aws_route_tables" "default" {
  vpc_id = data.aws_vpc.default.id
}

resource "aws_vpc_endpoint" "s3" {
  vpc_id            = data.aws_vpc.default.id
  service_name      = "com.amazonaws.${var.region}.s3"
  vpc_endpoint_type = "Gateway"
  route_table_ids   = data.aws_route_tables.default.ids
}

# Reads through the endpoint need no credentials, so API instances fetch payloads by URL.
resource "aws_s3_bucket_policy" "payloads" {
  bucket = aws_s3_bucket.payloads.id
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Sid       = "ReadThroughTheVpc"
      Effect    = "Allow"
      Principal = "*"
      Action    = "s3:GetObject"
      Resource  = "${aws_s3_bucket.payloads.arn}/*"
      Condition = { StringEquals = { "aws:SourceVpce" = aws_vpc_endpoint.s3.id } }
    }]
  })
}

# Named as the rds scheduler role is, with a suffix no fleet name has, which `aws-bench` sweeps
# by.
resource "aws_iam_role" "host" {
  name = "${local.rds_name}.host"
  path = "/espresso-bench/${var.region}/"
  assume_role_policy = jsonencode({
    Version = "2012-10-17"
    Statement = [{
      Effect    = "Allow"
      Principal = { Service = "ec2.amazonaws.com" }
      Action    = "sts:AssumeRole"
    }]
  })
}

resource "aws_iam_role_policy" "host" {
  name = "payloads"
  role = aws_iam_role.host.id
  policy = jsonencode({
    Version = "2012-10-17"
    Statement = [
      {
        Effect   = "Allow"
        Action   = ["s3:GetObject", "s3:PutObject", "s3:DeleteObject"]
        Resource = "${aws_s3_bucket.payloads.arn}/*"
      },
      {
        Effect   = "Allow"
        Action   = "s3:ListBucket"
        Resource = aws_s3_bucket.payloads.arn
      },
    ]
  })
}

resource "aws_iam_instance_profile" "host" {
  name = "${local.rds_name}.host"
  path = "/espresso-bench/${var.region}/"
  role = aws_iam_role.host.name
}
