# Storing an app's media in partage

For whoever sets up or writes an app that keeps its files in one of partage's
buckets. How the buckets work, and what differs from S3: [s3.md](s3.md).

## What the app needs

In partage, **Settings → Apps (S3)**: create a bucket, then an access key for the
app. The page then shows, once, all the app needs:

| setting | value |
|---|---|
| endpoint | `https://s3.files.example.com` |
| bucket | `my-app` |
| access key ID, secret access key | from that page |
| region | `us-east-1` (any works) |
| path-style addresses | yes |

Apps with S3 settings of their own (Nextcloud, Mastodon, Outline, Immich's
backups…) take these in their configuration. In your own app, keep the secret in
an environment variable on the server, never in a web page or a mobile app.

```sh
S3_ENDPOINT=https://s3.files.example.com
S3_BUCKET=my-app
S3_ACCESS_KEY_ID=PK…
S3_SECRET_ACCESS_KEY=…
```

## Showing files to people

* **Public bucket** (*Make downloads public*): the address of a file is
  `https://s3.files.example.com/my-app/avatars/42.jpg`, for good. Right for
  avatars, or a site's images: anyone who knows or guesses an address can
  download the file. Set `Cache-Control` when storing, so browsers keep it.
* **Private bucket** (the default): the app makes a signed link for each file it
  shows, valid for up to 7 days. Right for anything personal.

Either way, name files with something random (a UUID) rather than what people
called them: names never clash, a cached file never goes stale, and addresses
cannot be guessed.

## JavaScript

```js
// npm install @aws-sdk/client-s3 @aws-sdk/s3-request-presigner
import { S3Client, PutObjectCommand, GetObjectCommand, DeleteObjectCommand } from "@aws-sdk/client-s3";
import { getSignedUrl } from "@aws-sdk/s3-request-presigner";

const s3 = new S3Client({
  endpoint: process.env.S3_ENDPOINT,
  region: "us-east-1",
  forcePathStyle: true,
  credentials: {
    accessKeyId: process.env.S3_ACCESS_KEY_ID,
    secretAccessKey: process.env.S3_SECRET_ACCESS_KEY,
  },
});
const Bucket = process.env.S3_BUCKET;

// Store, link to, delete
await s3.send(new PutObjectCommand({ Bucket, Key: "photos/1.jpg", Body: bytes, ContentType: "image/jpeg" }));
const link = await getSignedUrl(s3, new GetObjectCommand({ Bucket, Key: "photos/1.jpg" }), { expiresIn: 3600 });
await s3.send(new DeleteObjectCommand({ Bucket, Key: "photos/1.jpg" }));

// Let a browser upload straight to partage, without going through the app
const upload = await getSignedUrl(s3, new PutObjectCommand({ Bucket, Key: "photos/2.jpg" }), { expiresIn: 600 });
```

In the page, with the `upload` address the app gave it (nothing to set up for
CORS):

```js
await fetch(upload, { method: "PUT", body: file, headers: { "Content-Type": file.type } });
```

A signed upload does not limit the size of what is sent: only the bucket's limit
does. Check the size afterwards (`HeadObjectCommand`) if it matters.

## Python

```python
# pip install boto3
import os, boto3
from botocore.config import Config

s3 = boto3.client(
    "s3",
    endpoint_url=os.environ["S3_ENDPOINT"],
    region_name="us-east-1",
    aws_access_key_id=os.environ["S3_ACCESS_KEY_ID"],
    aws_secret_access_key=os.environ["S3_SECRET_ACCESS_KEY"],
    config=Config(signature_version="s3v4", s3={"addressing_style": "path"}),
)
bucket = os.environ["S3_BUCKET"]

s3.upload_file("photo.jpg", bucket, "photos/1.jpg", ExtraArgs={"ContentType": "image/jpeg"})
link = s3.generate_presigned_url("get_object", Params={"Bucket": bucket, "Key": "photos/1.jpg"}, ExpiresIn=3600)
s3.delete_object(Bucket=bucket, Key="photos/1.jpg")
```

Django, with `pip install django-storages boto3`:

```python
STORAGES = {
    "default": {
        "BACKEND": "storages.backends.s3.S3Storage",
        "OPTIONS": {
            "endpoint_url": os.environ["S3_ENDPOINT"],
            "bucket_name": os.environ["S3_BUCKET"],
            "access_key": os.environ["S3_ACCESS_KEY_ID"],
            "secret_key": os.environ["S3_SECRET_ACCESS_KEY"],
            "region_name": "us-east-1",
            "addressing_style": "path",
            "signature_version": "s3v4",
            "file_overwrite": False,  # a taken name gets a suffix
            "querystring_auth": True,  # False if the bucket is public
        },
    },
    "staticfiles": {"BACKEND": "django.contrib.staticfiles.storage.StaticFilesStorage"},
}
```

## From a shell

```sh
export AWS_ENDPOINT_URL=$S3_ENDPOINT AWS_REGION=us-east-1 \
  AWS_ACCESS_KEY_ID=$S3_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY=$S3_SECRET_ACCESS_KEY
aws s3 sync ./media s3://my-app/media     # moves existing files in
```

## When something fails

| error | why |
|---|---|
| `QuotaExceeded` (403) | the bucket or the Drive is full: retrying does not help |
| `AccessDenied` | the key is for another bucket or read-only, or the link has expired |
| `SignatureDoesNotMatch` | wrong secret, or the server's clock or address differs from what was signed |
| `InvalidArgument` | a key partage does not take, like `a//b` |
| `ServiceUnavailable` (503) | the Storage Box cannot be reached: try again later |

Deleted by mistake? The admin can take files back for 7 days, from
**Trash → Deleted by apps**.
