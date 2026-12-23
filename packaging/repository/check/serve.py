"""The hosts the install script and the repositories use, for the containers of run.sh:

    serve.py CERTIFICATE KEY ROOT

ROOT/<publication>/{site,packages} and ROOT/archives. As on GitHub, a release file is a redirect to another
host. GET /select/NAME changes the publication for the client that asks; the first one is "1".
"""
import http.server
import pathlib
import ssl
import sys

ROOT = pathlib.Path(sys.argv[3])
selected = {}


class Handler(http.server.SimpleHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def find(self):
        """The file to serve, or the address to go to."""
        publication = ROOT / selected.get(self.client_address[0], "1")
        host, path = self.headers["Host"].partition(":")[0], self.path.partition("?")[0]
        releases = "/wallarium/wallarium/releases/download/"
        if host == "wallarium.github.io" and path.startswith("/wallarium/"):
            return publication / "site" / path.removeprefix("/wallarium/")
        if host == "github.com" and path.startswith(releases):
            return f"https://release-assets.githubusercontent.com/{path.removeprefix(releases)}?token=x"
        if host == "release-assets.githubusercontent.com":
            tag, name = path.strip("/").split("/")
            return publication / "packages" / name if tag == "packages" else ROOT / "archives" / name
        return None

    def do_GET(self):
        if self.path.startswith("/select/"):
            selected[self.client_address[0]] = self.path.removeprefix("/select/")
            return self.answer(200, b"")
        found = self.find()
        if isinstance(found, str):
            self.send_response(302)
            self.send_header("Location", found)
            self.send_header("Content-Length", "0")
            return self.end_headers()
        if found is None or ".." in found.parts or not found.is_file():
            return self.answer(404, b"not found")
        return self.answer(200, found.read_bytes())

    do_HEAD = do_GET

    def answer(self, status, body):
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)


server = http.server.ThreadingHTTPServer(("", 443), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(sys.argv[1], sys.argv[2])
server.socket = context.wrap_socket(server.socket, server_side=True)
server.serve_forever()
