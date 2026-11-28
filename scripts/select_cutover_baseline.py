"""Select the first-parent source revision before the candidate's latest migration."""

import argparse
from pathlib import Path, PurePosixPath
import re
import subprocess


MIGRATIONS = "crates/db/migrations"
DECLARATION = re.compile(
    r"^[ \t]*INSERT\s+INTO\s+(?:public\.)?gateway_schema_compatibility\s*"
    r"\(\s*migration_version\s*,\s*oldest_gateway_schema\s*\)\s*"
    r"VALUES\s*\(\s*(\d+)\s*,\s*(\d+)\s*\)\s*;",
    re.IGNORECASE | re.MULTILINE,
)


def git(repo, *args):
    return subprocess.check_output(["git", *args], cwd=repo, text=True).strip()


def migrations(repo, revision):
    versions = {}
    for path in git(repo, "ls-tree", "-r", "--name-only", revision, "--", MIGRATIONS).splitlines():
        name = PurePosixPath(path).name
        if name.endswith(".sql") and not name.endswith(".down.sql"):
            version = int(name.split("_", 1)[0])
            if version in versions:
                raise ValueError(f"{revision} contains more than one migration for schema {version}")
            versions[version] = path
    return versions


def expected_overlap(repo, revision, pending, baseline):
    compatible = True
    for version, path in pending.items():
        declarations = DECLARATION.findall(git(repo, "show", f"{revision}:{path}"))
        if not declarations:
            compatible = False
            continue
        if len(declarations) != 1:
            raise ValueError(f"{path} must have at most one compatibility declaration")
        declared_version, oldest = map(int, declarations[0])
        if declared_version != version or not 1 <= oldest <= version:
            raise ValueError(f"{path} has an invalid schema compatibility declaration")
        compatible = compatible and oldest <= baseline
    return compatible


def select(repo, *, deepen=False):
    revision = git(repo, "rev-parse", "HEAD")
    candidate = migrations(repo, revision)
    if not candidate:
        raise ValueError("The candidate has no database migrations")
    latest = max(candidate)
    while True:
        introduced = git(repo, "log", "--first-parent", "--diff-merges=first-parent", "--diff-filter=A", "--no-renames", "--no-patch",
                         "-1", "--format=%H", revision, "--", candidate[latest])
        if introduced:
            parent = subprocess.run(
                ["git", "rev-parse", "--verify", "--quiet", f"{introduced}^1"], cwd=repo,
                capture_output=True, text=True, check=False,
            )
            if parent.returncode == 0:
                baseline_revision = parent.stdout.strip()
                baseline = migrations(repo, baseline_revision)
                if baseline and max(baseline) < latest and all(candidate.get(v) == p for v, p in baseline.items()):
                    schema = max(baseline)
                    pending = {v: p for v, p in candidate.items() if v > schema}
                    return baseline_revision, schema, expected_overlap(repo, revision, pending, schema)
                raise ValueError("The prior source revision must contain a prefix of the candidate migrations")
        if not deepen or git(repo, "rev-parse", "--is-shallow-repository") != "true":
            raise ValueError("Could not find the first parent of the latest migration's introduction")
        previous_boundary = git(repo, "rev-parse", "--git-path", "shallow")
        boundary = repo / previous_boundary
        before = boundary.read_bytes()
        # Pull the next slice of commit history for this exact candidate, without tags or bulk blobs.
        git(repo, "fetch",
            "--deepen=32", "--no-tags", "--filter=blob:none", "origin", revision)
        if boundary.is_file() and boundary.read_bytes() == before:
            raise ValueError("Fetching history did not reveal an earlier first parent")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--deepen", action="store_true", help="Fetch more of the candidate's history when needed")
    args = parser.parse_args()
    try:
        revision, schema, overlap = select(Path.cwd(), deepen=args.deepen)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        parser.error(str(error))
    print(f"revision={revision}\nschema={schema}\noverlap={str(overlap).lower()}")


if __name__ == "__main__":
    main()
