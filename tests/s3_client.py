"""A few signed requests to an S3 service, without Perper and without packages.

The tests look at a bucket with it and clean up: what the library did is checked
by something else than the library.
"""

import hashlib
import hmac
import http.client
from datetime import UTC, datetime
from urllib.parse import quote, urlsplit
from xml.etree import ElementTree


class S3Client:
    """Path style addresses and the fourth version of the signature."""

    def __init__(self, endpoint, region, bucket, access_key, secret_key):
        self._url = urlsplit(endpoint)
        self._region, self._bucket = region, bucket
        self._access_key, self._secret_key = access_key, secret_key

    def request(self, method, key="", body=b"", query=None, headers=None):
        """Returns the status and the content of the answer."""
        now = datetime.now(UTC)
        path = f"/{quote(self._bucket)}/{quote(key)}"
        pairs = sorted((query or {}).items())
        search = "&".join(f"{quote(name, '')}={quote(value, '')}" for name, value in pairs)
        digest = hashlib.sha256(body).hexdigest()
        signed = {
            "host": self._url.netloc,
            "x-amz-content-sha256": digest,
            "x-amz-date": now.strftime("%Y%m%dT%H%M%SZ"),
            **{name.lower(): value for name, value in (headers or {}).items()},
        }
        names = ";".join(sorted(signed))
        lines = "".join(f"{name}:{signed[name]}\n" for name in sorted(signed))
        canonical = "\n".join([method, path, search, lines, names, digest])
        scope = f"{now:%Y%m%d}/{self._region}/s3/aws4_request"
        text = "\n".join(
            [
                "AWS4-HMAC-SHA256",
                signed["x-amz-date"],
                scope,
                hashlib.sha256(canonical.encode()).hexdigest(),
            ]
        )
        secret = f"AWS4{self._secret_key}".encode()
        for part in (*scope.split("/"), text):
            secret = hmac.new(secret, part.encode(), hashlib.sha256).digest()
        signed["authorization"] = (
            f"AWS4-HMAC-SHA256 Credential={self._access_key}/{scope}, "
            f"SignedHeaders={names}, Signature={secret.hex()}"
        )
        kinds = {"http": http.client.HTTPConnection, "https": http.client.HTTPSConnection}
        connection = kinds[self._url.scheme](self._url.netloc, timeout=30)
        try:
            connection.request(method, f"{path}?{search}" if search else path, body, signed)
            answer = connection.getresponse()
            return answer.status, answer.read()
        finally:
            connection.close()

    def _pages(self, query, names):
        """Every page of a list. ``names`` lead from one page to the next."""
        while True:
            status, body = self.request("GET", query=query)
            if status != 200:
                raise OSError(f"listing the bucket failed with {status}: {body[:300]!r}")
            page = ElementTree.fromstring(body)
            for element in page.iter():
                element.tag = element.tag.rpartition("}")[2]
            yield page
            if page.findtext("IsTruncated") != "true":
                return
            query = {**query, **{ours: page.findtext(theirs) for ours, theirs in names.items()}}

    def keys(self, prefix=""):
        """The objects below a prefix."""
        pages = self._pages(
            {"list-type": "2", "prefix": prefix}, {"continuation-token": "NextContinuationToken"}
        )
        return [found.findtext("Key") for page in pages for found in page.iter("Contents")]

    def uploads(self, prefix=""):
        """The files in parts that nobody has completed, as key and number."""
        pages = self._pages(
            {"uploads": "", "prefix": prefix},
            {"key-marker": "NextKeyMarker", "upload-id-marker": "NextUploadIdMarker"},
        )
        return [
            (found.findtext("Key"), found.findtext("UploadId"))
            for page in pages
            for found in page.iter("Upload")
        ]

    def clear(self, prefix):
        """Removes everything below a prefix. Returns what is left."""
        if not prefix.strip("/"):
            raise ValueError("this would empty the bucket")
        for key in self.keys(prefix):
            self.request("DELETE", key)
        for key, number in self.uploads(prefix):
            self.request("DELETE", key, query={"uploadId": number})
        return self.keys(prefix) + self.uploads(prefix)
