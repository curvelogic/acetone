#!/usr/bin/env python3
"""Replay the console examples of the manual's chapters.

    docs/manual/transcripts.py path/to/acetone [--bless] [CHAPTER...]

Every ```console block in the task chapters is run, command by command, and
what each command prints must be what the page shows. The exit status must be
non-zero exactly where the page shows an `error:` line, and for acetone's own
commands each line must come out on the right one of stdout and stderr.

These may differ from the page:

- Hashes. The first time a hash on the page meets a real one the two are tied,
  and from then on each must stand for the other, in later commands too.
- `/srv` and `/tmp`, which are directories of the run's own.
- What VOLATILE lists: process ids, times and sizes in bytes.
- `…` on the page, which stands for anything; alone on a line, for any lines.

HTML comments in a chapter, which readers do not see, say the rest:

    <!-- verify                       commands the reader is not shown; the
    cd /srv/registry                  functions in PRELUDE can be used
    -->
    <!-- verify: skip: REASON -->     the next block cannot be run, and why

With --bless, output that differs is written into the page.
"""

import argparse
import concurrent.futures
import difflib
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

SRC = Path(__file__).resolve().parent / "src"

# Chapters that run one after another in the same place, since each starts from
# the graph that the last one left. The chains do not touch each other.
CHAINS = [
    ["getting-started/first-graph.md"],
    ["getting-started/asset-registry.md", "working/query-cookbook.md"],
    ["working/importing.md"],
    [
        "working/history-branch-merge.md",
        "working/schema-and-indexes.md",
        "working/maintenance-and-migration.md",
    ],
    ["working/parallel-relationships.md"],
    ["recovery/runbook.md"],
]

PRELUDE = r"""
set -eu
# The registry as asset-registry.sh leaves it, in a new directory.
seed() {
    rm -rf "$1"; mkdir -p "$1"; cd "$1"
    sh "$src/getting-started/asset-registry.sh"
}
# A copy of the registry that `seed /srv/pristine` made, with the same commit.
fresh() {
    rm -rf "$1"; cp -a /srv/pristine "$1"; cd "$1"
}
# The registry as the asset-registry chapter leaves it: app1's services moved to
# app3 on a branch, and merged.
registry() {
    seed "$1"
    acetone branch decommission-app1
    acetone checkout decommission-app1
    acetone query 'CREATE (:Host {name: "app3", region: "eu-west", os: "linux"})'
    acetone query 'MATCH (s:Service)-[r:RUNS_ON]->(:Host {name: "app1"}), (h:Host {name: "app3"}) CREATE (s)-[:RUNS_ON]->(h) DELETE r'
    sleep 1
    acetone commit -m "decommission app1: move identity and billing to app3"
    acetone checkout main
    acetone query 'MATCH (s:Service {name: "postgres"}) SET s.version = "16.4"'
    sleep 1
    acetone commit -m "postgres upgraded to 16.4"
    sleep 1
    acetone merge decommission-app1 -m "merge decommission-app1"
}
"""

# Lines that acetone writes to stderr when a command succeeds. What was exported
# is said there when the table itself is on stdout.
NOTES = re.compile(r"note: |autodeclared ")
NOTES_OF_A_TABLE = re.compile(r"exported |note: ")
VOLATILE = r"after \d+\.\d+s after \d+ attempt|into \d+ bytes|size: \d+|pid=\d+ unix-time=\d+ start=\d+"
HEX = r"\b[0-9a-f]{2}/[0-9a-f]{38}\b|\b[0-9a-f]{40}\b|\b[0-9a-f]{7}\b"
TOKEN = re.compile(rf"(?P<hex>{HEX})|(?P<volatile>{VOLATILE})|(?P<any>…)")
DATES_A_COMMIT = re.compile(r"\bacetone (commit|merge|import|rekey|rename-rel-type)\b")


class Failure(Exception):
    pass


class Chain:
    """One place in which chapters run, and the hashes met there."""

    def __init__(self, acetone, bless):
        self.root = Path(os.path.realpath(tempfile.mkdtemp(prefix="acetone-manual-")))
        self.bless = bless
        self.cwd = self.root / "srv"
        for name in ("srv", "tmp", "home"):
            (self.root / name).mkdir()
        self.real = {}  # a hash on the page: the one it stands for here
        self.page = {}  # the other way
        self.renamed = {}  # with --bless: a hash to replace on the page
        self.last_commit = 0
        self.commands = 0
        self.skipped = []
        self.failures = []
        self.env = {
            "PATH": f"{acetone.parent}:{os.environ['PATH']}",
            "HOME": str(self.root / "home"),
            "LC_ALL": "C",
            "TZ": "UTC",
            "GIT_CONFIG_NOSYSTEM": "1",
        }
        for who in ("AUTHOR", "COMMITTER"):
            self.env[f"GIT_{who}_NAME"] = "manual"
            self.env[f"GIT_{who}_EMAIL"] = "manual@acetone.invalid"

    # ---- Hashes ----

    def tie(self, page, real):
        """Whether `page` can stand for `real`, from now on if not yet."""
        page, real = page.replace("/", ""), real.replace("/", "")
        if len(page) == 40:
            if self.real.get(page, real) != real or self.page.get(real, page) != page:
                return False
            self.real[page], self.page[real] = real, page
            return True
        known = [full for hash_, full in self.real.items() if hash_.startswith(page)]
        if known:
            return any(full.startswith(real) for full in known)
        return self.real.setdefault(page, real) == real

    def swap(self, text, table):
        """`text` with each hash that `table` knows put for its other."""

        def other(match):
            token = match[0]
            plain = token.replace("/", "")
            for one, two in table.items():
                if one.startswith(plain):
                    two = two[: len(plain)]
                    return f"{two[:2]}/{two[2:]}" if "/" in token else two
            return token

        return re.sub(HEX, other, text)

    def matches(self, shown, actual):
        pattern, hashes = "", []
        for line in shown:
            if line.strip() in ("…", "..."):
                pattern += r"(?:.*\n)*?"
                continue
            at = 0
            for token in TOKEN.finditer(line):
                pattern += re.escape(line[at : token.start()])
                at = token.end()
                if token["hex"]:
                    hashes.append(token[0])
                    pattern += "(" + re.sub("[0-9a-f]", "[0-9a-f]", token[0]) + ")"
                elif token["volatile"]:
                    pattern += re.sub(r"\d+", lambda _: r"\d+", token[0])
                else:
                    pattern += ".*"
            pattern += re.escape(line[at:]) + r"\n"
        found = re.fullmatch(pattern, actual)
        if not found:
            return False
        for page, real in zip(hashes, found.groups()):
            if not self.tie(page, real):
                if not self.bless or real.replace("/", "") not in self.page:
                    return False
                self.renamed[page] = self.page[real]
        return True

    # ---- Commands ----

    def run(self, script):
        """Run `script` in bash where the last one ended. `$src` is the manual's
        source, whose own path is not to be changed, wherever it is."""
        script = re.sub(
            r"(?<![\w/.])/(srv|tmp)\b", lambda m: f"{self.root}/{m[1]}", script
        )
        where = self.root / "cwd"
        done = subprocess.run(
            ["bash", "-c", f"src={shlex.quote(str(SRC))}\ntrap 'pwd -P > {shlex.quote(str(where))}' EXIT\n{script}"],
            cwd=self.cwd,
            env=self.env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=120,
        )
        self.cwd = Path(where.read_text().strip())
        out, err = (
            re.sub(r"[ \t]+$", "", text.replace(str(self.root), ""), flags=re.M)
            for text in (done.stdout, done.stderr)
        )
        return done.returncode, out, err

    def hidden(self, place, script):
        code, out, err = self.run(PRELUDE + script)
        self.last_commit = int(time.time())
        if code:
            raise Failure(f"{place}: the hidden commands failed:\n{out}{err}")

    def command(self, place, command, shown):
        """Run one command of a page. The lines to show, if they differ."""
        self.commands += 1
        command = self.swap(command, self.renamed)
        if DATES_A_COMMIT.search(command):
            # Commits of the same second have no order of their own in a log.
            while int(time.time()) <= self.last_commit:
                time.sleep(0.02)
        code, out, err = self.run(self.swap(command, self.real))
        if DATES_A_COMMIT.search(command):
            self.last_commit = int(time.time())

        shown = [self.swap(line.rstrip(), self.renamed) for line in shown]
        fails = any(line.startswith(("error: ", "fatal: ")) for line in shown)
        if re.search(r"\bacetone\b", command):
            wanted_out, wanted_err = [], []
            table = re.search(r"\bacetone export\b(?!.* -o )", command)
            notes = NOTES_OF_A_TABLE if table else NOTES
            in_error = False
            for line in shown:
                in_error = in_error or line.startswith("error: ")
                to_stderr = in_error or notes.match(line)
                (wanted_err if to_stderr else wanted_out).append(line)
            same = self.matches(wanted_out, out) and self.matches(wanted_err, err)
        else:
            same = self.matches(shown, out + err) or self.matches(shown, err + out)
        if same and fails == (code != 0):
            return None

        actual = self.swap(out + err, self.page).splitlines()
        if self.bless:
            for hash_ in re.findall(HEX, out + err):
                plain = hash_.replace("/", "")
                if len(plain) == 40 and plain not in self.page:
                    self.tie(plain, plain)
            return actual
        diff = difflib.unified_diff(shown, actual, "the page", "this run", "", "", 1, "")
        streams = f"exit status {code}; {len(out.splitlines())} line(s) on stdout, "
        streams += f"{len(err.splitlines())} on stderr"
        self.failures.append(
            "\n".join([f"{place}: $ {command}", f"  ({streams})", *diff])
        )
        return None

    def chapter(self, name):
        path = SRC / name
        lines = path.read_text().split("\n")
        edits, skip, at = [], None, 0
        while at < len(lines):
            line, start = lines[at], at + 1
            at += 1
            if match := re.fullmatch(r"<!-- verify: skip: (.+) -->", line.strip()):
                skip = match[1]
            elif line.strip() == "<!-- verify":
                end = lines.index("-->", at)
                self.hidden(f"{name}:{start}", "\n".join(lines[at:end]))
                at = end + 1
            elif line.strip().startswith("<!-- verify"):
                raise Failure(f"{name}:{start}: not a directive: {line}")
            elif line.strip() == "```console":
                indent = len(line) - len(line.lstrip())
                end = next(n for n in range(at, len(lines)) if lines[n].strip() == "```")
                if skip:
                    self.skipped.append(f"{name}:{start}: {skip}")
                else:
                    self.block(name, lines, at, end, indent, edits)
                skip, at = None, end + 1
        if edits or self.renamed:
            for first, last, new in reversed(edits):
                lines[first:last] = new
            path.write_text(self.swap("\n".join(lines), self.renamed))
            print(f"rewrote {len(edits)} output(s) in {name}")

    def block(self, name, lines, at, end, indent, edits):
        text = [line[indent:] for line in lines[at:end]]
        if not text or not text[0].startswith("$ "):
            raise Failure(f"{name}:{at}: a console block begins with a command")
        n = 0
        while n < len(text):
            place = f"{name}:{at + n + 1}"
            command = text[n][2:]
            n += 1
            while not complete(command):
                if n == len(text):
                    raise Failure(f"{place}: the command does not end")
                command += "\n" + text[n]
                n += 1
            first = n
            while n < len(text) and not text[n].startswith("$ "):
                n += 1
            new = self.command(place, command, text[first:n])
            if new is not None:
                pad = " " * indent
                new = [(pad + line).rstrip() for line in new]
                edits.append((at + first, at + n, new))


def complete(command):
    """Whether bash would run this, or wait for another line."""
    if command.endswith("\\"):
        return False
    try:
        shlex.split(command)
    except ValueError:
        return False
    return True


def run_chain(names, acetone, bless):
    chain = Chain(acetone, bless)
    try:
        for name in names:
            chain.chapter(name)
    except (Failure, subprocess.TimeoutExpired) as stop:
        chain.failures.append(str(stop))
    finally:
        shutil.rmtree(chain.root, ignore_errors=True)
    return chain


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("acetone", type=Path)
    parser.add_argument("chapters", nargs="*", help="only the chains with these")
    parser.add_argument("--bless", action="store_true")
    args = parser.parse_args()

    listed = {name for chain in CHAINS for name in chain}
    present = {
        str(path.relative_to(SRC))
        for part in ("getting-started", "working", "recovery")
        for path in (SRC / part).glob("*.md")
        if "```console" in path.read_text()
    }
    if listed != present:
        sys.exit(f"CHAINS and the chapters differ: {sorted(listed ^ present)}")

    chains = [
        chain
        for chain in CHAINS
        if not args.chapters or any(n in name for n in args.chapters for name in chain)
    ]
    acetone = args.acetone.resolve()
    with concurrent.futures.ThreadPoolExecutor() as pool:
        done = list(pool.map(lambda c: run_chain(c, acetone, args.bless), chains))

    for chain in done:
        for skipped in chain.skipped:
            print(f"  not run: {skipped}")
    failures = [failure for chain in done for failure in chain.failures]
    for failure in failures:
        print(f"\nFAIL {failure}", file=sys.stderr)
    commands = sum(chain.commands for chain in done)
    if failures:
        sys.exit(f"\ntranscripts: {len(failures)} failure(s) in {commands} commands")
    print(f"transcripts: {commands} commands print what the manual shows")


if __name__ == "__main__":
    main()
