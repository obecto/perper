"""A small S3-compatible server in this process, which can keep an upload waiting."""

import hashlib
import io
import select
import socket
import threading
import time
from datetime import UTC, datetime
from email.utils import formatdate
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlsplit
from xml.sax.saxutils import escape

from perper import StorageConfig


class S3Server(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self):
        super().__init__(("127.0.0.1", 0), _Handler)
        self.lock = threading.Lock()
        #: Every request: the method and the key, or the prefix of a listing.
        self.requests = []
        #: How many entries one page of a listing has.
        self.page_size = 1000
        self.objects = {}
        #: When each object was written, in seconds since the epoch.
        self.times = {}
        #: How long each upload waits whose key contains the text.
        self.delays = {}
        #: The keys of those, as soon as they wait.
        self.waiting = []
        #: What became of them: the key, whether it was stored, and when.
        self.delayed = []

    def __enter__(self):
        threading.Thread(target=self.serve_forever, daemon=True).start()
        return self

    def __exit__(self, *_):
        self.shutdown()
        self.server_close()

    def handle_error(self, request, client_address):
        pass  # A client may close its connection at any time.

    def storage(self, cache_dir):
        return StorageConfig.s3(
            "bucket",
            "here",
            endpoint=f"http://127.0.0.1:{self.server_port}",
            allow_http=True,
            access_key_id="test",
            secret_access_key="test",
            cache_dir=str(cache_dir),
        )


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def parse_request(self):
        if not super().parse_request():
            return False
        url = urlsplit(self.path)
        self.key = unquote(url.path).removeprefix("/bucket").removeprefix("/")
        self.query = {name: value for name, [value] in parse_qs(url.query, True).items()}
        if self.headers.get("transfer-encoding") == "chunked":
            self.body = _chunks(self.rfile)
        else:
            self.body = self.rfile.read(int(self.headers.get("content-length", 0)))
        if self.headers.get("content-encoding") == "aws-chunked":  # The SDK of AWS adds a checksum.
            self.body = _chunks(io.BytesIO(self.body))
        is_list = "list-type" in self.query
        name = ("LIST", self.query.get("prefix", "")) if is_list else (self.command, self.key)
        self.server.requests.append(name)
        return True

    def answer(self, code, body=b"", **headers):
        self.send_response(code)
        for name, value in {"content-length": len(body), **headers}.items():
            self.send_header(name.replace("_", "-"), str(value))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def client_leaves(self, seconds):
        """Whether the client closes its connection before the time is over."""
        if not select.select([self.connection], [], [], seconds)[0]:
            return False
        return not self.connection.recv(1, socket.MSG_PEEK)

    def do_PUT(self):
        delay = next((d for text, d in self.server.delays.items() if text in self.key), None)
        if delay is not None:
            self.server.waiting.append(self.key)
            is_stored = not self.client_leaves(delay)
            self.server.delayed.append((self.key, is_stored, time.time()))
            if not is_stored:
                self.close_connection = True
                return
        with self.server.lock:
            if self.headers.get("if-none-match") == "*" and self.key in self.server.objects:
                return self.answer(412)
            self.server.objects[self.key] = self.body
            self.server.times[self.key] = time.time()
        self.answer(200, etag=_etag(self.body))

    def do_GET(self):
        if "list-type" in self.query:
            return self.list()
        if "uploads" in self.query:  # It takes no files in parts.
            return self.answer(200, b"<ListMultipartUploadsResult/>")
        body = self.server.objects.get(self.key)
        if body is None:
            return self.answer(404, b"<Error><Code>NoSuchKey</Code></Error>")
        written = self.server.times.get(self.key, time.time())
        headers = {"etag": _etag(body), "last_modified": formatdate(written, usegmt=True)}
        if (wanted := self.headers.get("range")) is None:
            return self.answer(200, body, **headers)
        first, last = wanted.removeprefix("bytes=").split("-")
        start = int(first) if first else max(0, len(body) - int(last))
        end = min(len(body), int(last) + 1) if first and last else len(body)
        headers["content_range"] = f"bytes {start}-{end - 1}/{len(body)}"
        self.answer(206, body[start:end], **headers)

    do_HEAD = do_GET

    def list(self):
        prefix, after = self.query.get("prefix", ""), self.query.get("start-after", "")
        after = self.query.get("continuation-token", after)
        with self.server.lock:
            objects = sorted(self.server.objects.items())
            times = dict(self.server.times)
        found, last, rest = {}, None, ""
        for key, body in objects:
            if key.startswith(prefix) and key > after:
                if len(found) == self.server.page_size:
                    token = f"<NextContinuationToken>{escape(last)}</NextContinuationToken>"
                    rest = f"<IsTruncated>true</IsTruncated>{token}"
                    break
                last = key
                directory, slash, _ = key[len(prefix) :].partition("/")
                if slash and "delimiter" in self.query:
                    name = escape(prefix + directory + "/")
                    text = f"<CommonPrefixes><Prefix>{name}</Prefix></CommonPrefixes>"
                    found[prefix + directory] = text
                else:
                    written = datetime.fromtimestamp(int(times.get(key, time.time())), UTC)
                    found[key] = (
                        f"<Contents><Key>{escape(key)}</Key><Size>{len(body)}</Size>"
                        f"<LastModified>{written:%Y-%m-%dT%H:%M:%S}.000Z</LastModified>"
                        f"<ETag>{escape(_etag(body))}</ETag></Contents>"
                    )
        text = f"<ListBucketResult>{''.join(found.values())}{rest}</ListBucketResult>"
        self.answer(200, text.encode())

    def do_DELETE(self):
        with self.server.lock:
            self.server.objects.pop(self.key, None)
        self.answer(204)

    def do_POST(self):
        assert "delete" in self.query, self.path
        keys = [part.split("</Key>")[0] for part in self.body.decode().split("<Key>")[1:]]
        with self.server.lock:
            for key in keys:
                self.server.objects.pop(key, None)
        gone = "".join(f"<Deleted><Key>{key}</Key></Deleted>" for key in keys)
        self.answer(200, f"<DeleteResult>{gone}</DeleteResult>".encode())


def _chunks(file):
    """The content of a chunked body, read together with the lines after its last chunk."""
    content = b""
    while size := int(file.readline().split(b";")[0], 16):
        content += file.read(size)
        file.readline()
    while file.readline().strip():
        pass
    return content


def _etag(body):
    return f'"{hashlib.md5(body).hexdigest()}"'
