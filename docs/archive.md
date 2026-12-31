# Archiving captures to S3

`agentsight report archive` uploads a completed capture database to Amazon S3
or an S3-compatible store (MinIO, Ceph RGW, Cloudflare R2, and similar), from
the node that holds it.

```bash
# Latest agentsight-*.db in the current directory, gzipped, SSE-S3
agentsight report archive s3://my-bucket/agentsight/node-1 --gzip --sse aes256

# A specific capture plus its JSON snapshot, SSE-KMS with a chosen key
agentsight report archive --db agentsight-20261214-010203.db \
  s3://my-bucket/agentsight/node-1 --snapshot --sse aws:kms --sse-kms-key-id alias/agentsight

# S3-compatible endpoint (plain http is allowed only when the URL says http://)
agentsight report archive s3://captures/node-1 --endpoint http://127.0.0.1:9000 --region us-east-1
```

## Local capture, S3 archival, and the Controller

- **Local capture.** `record` writes `agentsight-*.db` on the node. That file is
  the source of truth; archiving does not move or delete it.
- **S3 archival.** `report archive` is a separate, explicit step that copies a
  capture to object storage. It runs on the node, talks to S3 directly, and
  never sends telemetry through the Controller.
- **Controller.** The Controller coordinates Nodes (sign-in, organization and
  Node discovery, optional relay). It is not a telemetry store and plays no part
  in archival.

## What is uploaded

- The capture database, as a consistent single-file copy taken with SQLite
  `VACUUM INTO`. A database still open by a recorder, or with rows still in its
  WAL file, is copied as its last committed state. For a complete archive, run
  it after `record` has stopped.
- With `--snapshot`, also the JSON snapshot that `report export` writes
  (`--audit-limit` caps its audit events, as in `report export`).
- With `--gzip`, each object is gzip-compressed (with a fixed header, so the
  same capture always produces the same bytes).

Archiving adds no content: the database holds what `record` captured under its
own content and redaction settings (`--content-redaction` and related options).
Review those settings before archiving captures that may contain prompts or
responses, and restrict the bucket accordingly.

## Object names and retries

Objects are named

```text
<prefix>/<capture name>/<first 16 hex of sha256>.db[.gz]
<prefix>/<capture name>/<same hash>.snapshot.json[.gz]
```

where the capture name is the database file name without `.db`. The hash is
taken over the uploaded database bytes, so the name is deterministic. The
snapshot is built from that same database copy and shares its hash; its own
bytes differ between runs because it records when it was generated:

- Running the command again for the same capture targets the same key. If an
  object of the same size is already there, the upload is skipped and the
  command prints `already archived`.
- An interrupted upload can simply be run again. Files above 8 MiB go up as a
  multipart upload; on a failure AgentSight aborts the multipart upload. A
  bucket lifecycle rule with `AbortIncompleteMultipartUpload` is still
  recommended, for uploads killed before they could be aborted.
- A capture that changed after an earlier archive gets a new key next to the
  old one instead of overwriting it.

On success the command prints one line per object with its `s3://` URL, size
and SHA-256, and exits 0; on any failure it exits non-zero with the S3 error and
a hint (access denied, missing bucket, no credentials).

## Credentials and configuration

Credentials come from the standard AWS environment, in this order:

1. `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` (and `AWS_SESSION_TOKEN`);
2. web identity (`AWS_WEB_IDENTITY_TOKEN_FILE` + `AWS_ROLE_ARN`, as set by EKS);
3. the ECS/EKS container credentials endpoint;
4. the EC2 instance profile, through IMDSv2.

On an EC2 instance with an instance role, nothing has to be configured besides
the region. Shared config profiles (`~/.aws/config`, SSO) are not read
directly; export them first, for example
`eval "$(aws configure export-credentials --format env)"`.

| Setting | Option | Environment |
| --- | --- | --- |
| Region | `--region` | `AWS_REGION`, `AWS_DEFAULT_REGION` (default `us-east-1`) |
| Endpoint | `--endpoint` | `AWS_ENDPOINT_URL` (an `http://` URL here also needs `AWS_ALLOW_HTTP=true`) |
| Server-side encryption | `--sse aes256` or `--sse aws:kms` | `AWS_SERVER_SIDE_ENCRYPTION` |
| KMS key | `--sse-kms-key-id` | `AWS_SSE_KMS_KEY_ID` |

The credentials need `s3:PutObject` and `s3:GetObject` (for the existence
check) on the prefix, plus `s3:AbortMultipartUpload`, and `kms:GenerateDataKey`
when SSE-KMS is used.
