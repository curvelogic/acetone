#!/usr/bin/env python3
"""A dependency-free acetone daemon client, in a language that is not Rust.

`acetone serve` speaks a length-prefixed JSON frame protocol over a local unix
domain socket, so that any language can drive a full session without an acetone
library. This is the worked example: the standard library only, and a method for
every verb. The protocol is described in docs/protocol.md; in short:

  * Every frame is a 4-byte big-endian unsigned length, then that many bytes
    of UTF-8 JSON, 16 MiB at most.
  * On connect the daemon sends {"acetone": {"protocol": N, "version": "..."}}
    and the client replies {"acetone": {"protocol": N}}.
  * A request is {"id": <any>, "verb": "...", "params": {...}}. For
    `schema-apply` and `import`, {"chunk": "..."} frames and one
    {"chunk_end": true} follow it: the document itself, never a path.
  * The reply is any number of streamed frames (`row`, `advisory`, `chunk`,
    `table`, `finding`), then EXACTLY ONE terminal frame: {"id", "ok": {...}}
    or {"id", "error": {"kind", "message"}}. Each repeats the request's `id`.
  * An error without an `id` is about the connection, not a request, and the
    daemon closes the connection after it.

Usage:
    # The demo imports and writes `Demo {id}` nodes. An import needs a clean
    # workspace, so declare the label and commit before serving.
    acetone --repo path/to/repo declare-label Demo --key id --type id:string
    acetone --repo path/to/repo commit -m setup
    acetone --repo path/to/repo serve --socket /tmp/acetone.sock &
    python3 acetone_daemon_client.py /tmp/acetone.sock [demo-nodes.ndjson]
"""

import json
import socket
import struct
import sys

PROTOCOL = 1

# A payload is sent in pieces of this many bytes. Any size up to a frame works,
# but the daemon has room for only a few large frames at one time.
CHUNK_BYTES = 64 * 1024


class AcetoneError(RuntimeError):
    """The daemon's typed error. `kind` is for a program, `message` for a
    person. `locked` and `busy` are worth a retry, the second on a new
    connection."""

    def __init__(self, error):
        self.kind = error.get("kind", "error")
        self.message = error.get("message", "")
        super().__init__(f"{self.kind}: {self.message}")


class Reply:
    """What a request streamed back, and its terminal `ok`."""

    def __init__(self):
        self.columns = []
        self.rows = []
        self.advisories = []
        self.findings = []
        # (announcement, text) for each table. A verb that streams one text
        # announces nothing: it is under None.
        self.tables = []
        self.ok = None

    @property
    def text(self):
        return "".join(text for _, text in self.tables)


class AcetoneClient:
    """One connection to an `acetone serve` daemon, which takes one request at a
    time: open more connections for concurrency. All of them share the
    repository's one workspace and current branch."""

    def __init__(self, socket_path):
        self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._sock.connect(socket_path)
        self._next_id = 0
        hello = self._read_frame()
        # A daemon at its connection limit says so in place of a hello.
        if "error" in hello:
            raise AcetoneError(hello["error"])
        peer = hello.get("acetone", {}).get("protocol")
        if peer != PROTOCOL:
            raise RuntimeError(f"daemon speaks protocol {peer}, this client speaks {PROTOCOL}")
        self._send_frame({"acetone": {"protocol": PROTOCOL}})

    # --- reading and writing the graph -------------------------------------
    def query(self, cypher, parameters=None, autodeclare=None, at=None):
        """Run one openCypher query, read or write. Returns (columns, rows, ok):
        rows is a list of value-lists, ok the terminal summary, with a `write`
        object for a write. `parameters` is a dict bound as `$name`: pass
        untrusted input this way, never by formatting it into `cypher`.
        `autodeclare=True` lets a write coin relationship types; `at` reads
        a past version."""
        reply = self._request(
            "query", cypher=cypher, parameters=parameters, autodeclare=autodeclare, at=at
        )
        return reply.columns, reply.rows, reply.ok

    def status(self):
        """The document that `acetone status --json` prints."""
        return self._request("status").ok

    def schema(self, at=None):
        """The document that `acetone schema --json` prints. Give a changed
        copy, as JSON text, to schema_apply()."""
        return self._request("schema", at=at).ok

    def schema_apply(self, document, dry_run=None):
        """Apply a schema document (JSON text). Returns (ok, plan lines)."""
        reply = self._request("schema-apply", payload=document, dry_run=dry_run)
        return reply.ok, reply.advisories

    def import_source(
        self,
        source,
        format,
        label=None,
        edge=None,
        from_=None,
        to=None,
        disc=None,
        labels=None,
        branch=None,
        message=None,
        author=None,
        batch_size=None,
    ):
        """Import CSV, JSON or NDJSON text as nodes of `label` or relationships
        of type `edge`, and commit it. The workspace must be clean. `from_`,
        `to`, `disc` and `labels` are the import command's `--from`, `--to`,
        `--disc` and `--labels`."""
        params = {"from": from_, "to": to}
        return self._request(
            "import",
            payload=source,
            format=format,
            label=label,
            edge=edge,
            disc=disc,
            labels=labels,
            branch=branch,
            message=message,
            author=author,
            batch_size=batch_size,
            **params,
        ).ok

    def export(self, format, label=None, edge=None):
        """One table's text, or with neither `label` nor `edge` every table's.
        Returns a list of (announcement, text): the announcement says which
        table it is, and is None if you named one."""
        return self._request("export", format=format, label=label, edge=edge).tables

    # --- history -----------------------------------------------------------
    def commit(self, message, trailer=None, allow_empty=None, author=None):
        """Commit the shared workspace. `trailer` is a list of "Key=value"
        strings, `author` {"name": ..., "email": ...}. With no author the
        commit has a neutral one, never the daemon's own."""
        return self._request(
            "commit", message=message, trailer=trailer, allow_empty=allow_empty, author=author
        ).ok

    def branch(self, name=None, refspec=None, delete=None):
        """List the branches, create `name` (at `refspec`), or `delete` one."""
        return self._request("branch", name=name, refspec=refspec, delete=delete).ok

    def checkout(self, branch):
        """Switch the current branch, for every connection."""
        return self._request("checkout", branch=branch).ok

    def merge(self, refspec, message=None, author=None):
        """Merge `refspec` into the current branch. Conflicts are data, not an
        error: `outcome` is then "conflicts", and `conflicts` lists them."""
        return self._request("merge", refspec=refspec, message=message, author=author).ok

    def abort_merge(self):
        """Give up the merge in progress."""
        return self._request("merge", abort=True).ok

    def resolve(self, side):
        """Settle every conflict left with one side, "ours" or "theirs"; then
        commit. To settle them one by one, write the values you want."""
        return self._request("resolve", **{f"all_{side}": True}).ok

    def discard(self):
        """Throw away the workspace's uncommitted changes: every connection's,
        not only this one's."""
        return self._request("discard").ok

    def report(self, from_, to, as_json=None):
        """The changes from one version to another: Markdown, or with `as_json`
        the parsed JSON document. Returns (report, ok)."""
        reply = self._request("report", **{"from": from_, "to": to, "json": as_json})
        return (json.loads(reply.text) if as_json else reply.text), reply.ok

    def fsck(self):
        """Check the repository. Returns (ok, findings). Damage is data, not an
        error: look at `clean`."""
        reply = self._request("fsck")
        return reply.ok, reply.findings

    def close(self):
        self._sock.close()

    # --- requests ----------------------------------------------------------
    def _request(self, verb, payload=None, **params):
        self._next_id += 1
        request_id = self._next_id
        # The daemon refuses a null, so what was not given is left out.
        params = {name: value for name, value in params.items() if value is not None}
        # Before the request goes: text that is not valid Unicode raises here,
        # where the daemon is not yet waiting for the rest of a payload.
        data = None if payload is None else payload.encode("utf-8")
        try:
            self._send_frame({"id": request_id, "verb": verb, "params": params})
            if data is not None:
                for piece in pieces(data):
                    self._send_frame({"id": request_id, "chunk": piece})
                self._send_frame({"id": request_id, "chunk_end": True})
        except (BrokenPipeError, ConnectionResetError):
            # The daemon gave up on the payload. Its reason is waiting.
            pass
        return self._read_reply(request_id)

    def _read_reply(self, request_id):
        reply = Reply()
        while True:
            frame = self._read_frame()
            if "error" in frame and frame.get("id") is None:
                raise AcetoneError(frame["error"])
            if frame.get("id") != request_id:
                raise RuntimeError(f"a reply to {frame.get('id')!r}, not to {request_id}")
            if "row" in frame:
                reply.columns = frame["row"]["columns"]
                reply.rows.append(frame["row"]["values"])
            elif "advisory" in frame:
                reply.advisories.append(frame["advisory"])
            elif "finding" in frame:
                reply.findings.append(frame["finding"])
            elif "table" in frame:
                reply.tables.append((frame["table"], ""))
            elif "chunk" in frame:
                table, text = reply.tables.pop() if reply.tables else (None, "")
                reply.tables.append((table, text + frame["chunk"]))
            elif "ok" in frame:
                reply.ok = frame["ok"]
                return reply
            elif "error" in frame:
                raise AcetoneError(frame["error"])
            else:
                raise RuntimeError(f"unexpected frame: {frame}")

    # --- framing -----------------------------------------------------------
    def _send_frame(self, obj):
        body = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self._sock.sendall(struct.pack(">I", len(body)) + body)

    def _read_exactly(self, n):
        buf = bytearray()
        while len(buf) < n:
            part = self._sock.recv(n - len(buf))
            if not part:
                raise RuntimeError("the daemon closed the connection")
            buf.extend(part)
        return bytes(buf)

    def _read_frame(self):
        (length,) = struct.unpack(">I", self._read_exactly(4))
        return json.loads(self._read_exactly(length).decode("utf-8"))


def pieces(data):
    """The UTF-8 text `data` in pieces of at most CHUNK_BYTES, none of which
    ends inside a character."""
    start = 0
    while start < len(data):
        end = min(start + CHUNK_BYTES, len(data))
        while end < len(data) and data[end] & 0xC0 == 0x80:
            end -= 1
        yield data[start:end].decode("utf-8")
        start = end


def main():
    if len(sys.argv) not in (2, 3):
        print(__doc__)
        sys.exit(2)
    client = AcetoneClient(sys.argv[1])
    try:
        # Text that cannot be sent is refused here, and the connection is still
        # good for the next request.
        try:
            client.import_source('{"id": "\ud800"}', "ndjson", label="Demo")
        except UnicodeEncodeError as e:
            print("not sent:", type(e).__name__)

        # Imports first, while the workspace is clean: each one commits.
        source = '{"id": "imported-1"}\n{"id": "imported-2"}\n'
        print("imported:", client.import_source(source, "ndjson", label="Demo"))
        if len(sys.argv) == 3:
            with open(sys.argv[2], encoding="utf-8") as file:
                print("imported the file:", client.import_source(file.read(), "ndjson", label="Demo"))

        # A write: the terminal ok carries the counts of what changed.
        _, _, ok = client.query("CREATE (:Demo {id: 'from-python'})")
        print("wrote:", ok["write"])

        # A read sees the write on the same live workspace.
        columns, rows, _ = client.query(
            "MATCH (d:Demo {id: 'from-python'}) RETURN d.id"
        )
        print("read:", columns, "->", rows)

        # Untrusted input binds as $name, literally: this id creates one node
        # and deletes nothing.
        hostile = "x' }) DETACH DELETE (d) //"
        client.query("CREATE (:Demo {id: $id})", parameters={"id": hostile})
        _, rows, _ = client.query(
            "MATCH (d:Demo {id: $id}) RETURN d.id", parameters={"id": hostile}
        )
        print("parameterised:", rows)

        # Evolve the schema: read it, add to it, apply it.
        schema = client.schema()
        schema["labels"].append({"name": "Note", "key": ["id"], "types": {"id": "string"}})
        applied, plan = client.schema_apply(json.dumps(schema))
        print("schema-applied:", applied, plan)
        client.query("CREATE (:Note {id: 'n1'})")

        # Coin a relationship type that the schema does not have.
        _, _, ok = client.query(
            "MATCH (a:Demo {id: 'from-python'}) "
            "CREATE (a)-[:`relates to`]->(:Demo {id: 'sibling'})",
            autodeclare=True,
        )
        print("coined+wrote:", ok["write"])
        print("status:", client.status())
        print("committed:", client.commit("demo work", trailer=["Demo-Step=1"]))

        # Branch, edit, merge.
        client.branch(name="feature")
        client.checkout("feature")
        client.query("CREATE (:Note {id: 'n2', text: 'on feature'})")
        client.commit(
            "feature work", author={"name": "Python Client", "email": "py@example.com"}
        )
        client.checkout("main")
        print("merged:", client.merge("feature"))

        # Two branches change one property: the merge stops, and says where.
        client.checkout("feature")
        client.query("MATCH (n:Note {id: 'n2'}) SET n.text = 'theirs'")
        client.commit("their text")
        client.checkout("main")
        client.query("MATCH (n:Note {id: 'n2'}) SET n.text = 'ours'")
        client.commit("our text")
        merged = client.merge("feature")
        (conflict,) = merged["conflicts"]
        print("conflict:", conflict["property"], conflict["ours"], conflict["theirs"])
        print("aborted:", client.abort_merge())
        client.merge("feature")
        print("resolved:", client.resolve("theirs"))
        client.commit("merge feature")
        _, rows, _ = client.query("MATCH (n:Note {id: 'n2'}) RETURN n.text")
        print("after resolve:", rows)

        # What changed, for a program and for a person.
        changes, counts = client.report("main~1", "main", as_json=True)
        print("report:", counts, [node["key"] for node in changes["nodes"]])
        markdown, _ = client.report("main~1", "main")
        print("report begins:", markdown.splitlines()[0])

        # One table, and all of them.
        ((_, text),) = client.export("ndjson", label="Note")
        print("exported Note:", len(text.splitlines()), "rows")
        print("exported:", [table["name"] for table, _ in client.export("csv")])

        # Give up a failed batch.
        client.query("CREATE (:Demo {id: 'abandoned'})")
        print("discarded:", client.discard())
        _, rows, _ = client.query("MATCH (d:Demo {id: 'abandoned'}) RETURN d.id")
        print("after discard:", rows)

        # A refusal has a kind, and the connection goes on.
        try:
            client.checkout("no-such-branch")
        except AcetoneError as error:
            print("refused:", error.kind)
        print("fsck:", client.fsck())
    finally:
        client.close()


if __name__ == "__main__":
    main()
