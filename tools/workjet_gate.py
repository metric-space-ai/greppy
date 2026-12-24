#!/usr/bin/env python3
"""Run one required check of `main` on a build machine of the team.

    tools/workjet_gate.py GATE COMMIT [--list]

The commands are read from the GitHub workflows, so there is one list of them:
every `run` step of the job that applies to Linux is executed as written. The
source has to be exactly COMMIT as it is on GitHub. Actions (`uses`) only bring
tools; the machine has to have those, and a missing one fails the gate.
"""
import argparse
import hashlib
import json
import os
import pathlib
import pwd
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time

REPOSITORY = "metric-space-ai/greppy"
JOBS = {
    "linux-check": ("Workjet / Linux build-test-lint", "ci.yml", "check", ["sqlite3", "nvcc"]),
    "real-assets": ("Workjet / Linux real embedded assets", "ci.yml", "real-assets-link", ["nvcc", "jq"]),
    "chunk-cow": ("Workjet / Linux Chunk-CoW", "filesystem-cow.yml", "core-contract", []),
    "fuse3": ("Workjet / Linux FUSE3", "filesystem-cow.yml", "linux-fuse3", ["fusermount3"]),
    "cow-performance": (
        "Workjet / Linux CoW performance", "filesystem-cow.yml", "linux-release-performance",
        ["fusermount3", "node", "npm"]),
    "agent-lifecycle": (
        "Workjet / Linux agent lifecycle", "filesystem-cow.yml", "portable-agent-contract", []),
    "rustsec": ("Workjet / RustSec", "security-audit.yml", "rustsec", []),
}
SPECIAL = {
    "codeql-actions": "Workjet / CodeQL actions",
    "codeql-rust": "Workjet / CodeQL Rust",
    "dependency-review": "Workjet / dependency review",
}
# The bundle of the pinned codeql-action in codeql.yml.
CODEQL_URL = ("https://github.com/github/codeql-action/releases/download/"
              "codeql-bundle-v2.26.0/codeql-bundle-linux64.tar.gz")
CODEQL_SHA256 = "0144d4bc415aee0d5638119dfb626a2d8689e2ff21758ba211a3984862b8522c"


def evaluate(expression, context):
    """The small part of the GitHub expression language that our workflows use."""
    tokens = re.findall(r"'[^']*'|&&|\|\||==|!=|!|[()]|[A-Za-z_][\w.-]*|\S", expression)
    python = []
    skip = 0
    for index, token in enumerate(tokens):
        if skip:
            skip -= 1
        elif token.startswith("'") or token in ("==", "!=", "(", ")"):
            python.append(token)
        elif token in ("&&", "||", "!"):
            python.append({"&&": " and ", "||": " or ", "!": " not "}[token])
        elif token in ("always", "success") and tokens[index + 1:index + 3] == ["(", ")"]:
            python.append("True")
            skip = 2
        elif token in context:
            python.append(repr(context[token]))
        else:
            raise SystemExit(f"cannot evaluate {token!r} in {expression!r}")
    return eval("".join(python), {"__builtins__": {}})  # only literals and operators


def expand(text, context):
    return re.sub(r"\$\{\{(.*?)\}\}", lambda m: str(evaluate(m.group(1), context)), str(text), flags=re.S)


def load_yaml(path):
    try:
        import yaml
    except ImportError:
        folder = tempfile.mkdtemp(prefix="pyyaml-")
        subprocess.run([sys.executable, "-m", "pip", "install", "-q", "--target", folder, "pyyaml==6.0.2"], check=True)
        sys.path.insert(0, folder)
        import yaml
    return yaml.safe_load(path.read_text())


def job_steps(gate, context):
    _, workflow, job_name, _ = JOBS[gate]
    document = load_yaml(pathlib.Path(".github/workflows") / workflow)
    job = document["jobs"][job_name]
    shared = {**document.get("env", {}), **job.get("env", {})}
    for step in job["steps"]:
        name = step.get("name") or step.get("uses")
        if "if" in step and not evaluate(str(step["if"]).removeprefix("${{").removesuffix("}}"), context):
            continue
        if "uses" in step:
            yield name, None, {}
            continue
        script = step["run"]
        if "sudo apt-get" in script:
            # The packages are the machine's; what the step checks afterwards stays.
            script = "\n".join(line for line in script.splitlines() if "sudo apt-get" not in line)
        environment = {**shared, **step.get("env", {})}
        yield name, expand(script, context), {k: expand(v, context) for k, v in environment.items()}


def execute(name, command, environment):
    print(f"\n=== {name}", flush=True)
    start = time.time()
    code = subprocess.run(command, env={**os.environ, **environment}).returncode
    print(f"=== {name}: exit {code} after {time.time() - start:.0f} s", flush=True)
    return {"step": name, "exit": code, "seconds": round(time.time() - start)}


def bind_source(commit):
    """Make this folder the checkout of COMMIT and refuse any difference."""
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise SystemExit("COMMIT has to be a full commit id")
    if not pathlib.Path(".git").exists():
        subprocess.run(["git", "init", "-q"], check=True)
        # Some mutation proofs fetch an older commit from origin.
        subprocess.run(["git", "remote", "add", "origin", f"https://github.com/{REPOSITORY}"], check=True)
        subprocess.run(["git", "fetch", "-q", "--depth", "1", "origin", commit], check=True)
        subprocess.run(["git", "update-ref", "HEAD", commit], check=True)
        subprocess.run(["git", "reset", "-q", "--mixed", commit], check=True)
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    if head != commit:
        raise SystemExit(f"the source is {head}, not {commit}")
    check_clean("before the gate")


def check_clean(when):
    changes = subprocess.check_output(["git", "status", "--porcelain"], text=True)
    if changes:
        raise SystemExit(f"the source differs from the commit {when}:\n{changes}")


def check_folders():
    """Say at once, and not after an hour, that the folders of this run do not
    fit: Unix sockets have short names, and greppy keeps proofs only where
    nobody else can write."""
    home = pathlib.Path(os.environ["HOME"]).resolve()
    # The home folder of this run alone, as fresh as on GitHub's runners.
    own = home != pathlib.Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()
    print(f"HOME={home} TMPDIR={os.environ.get('TMPDIR')}", flush=True)
    if own and len(tempfile.gettempdir()) > 50:
        short = home / "tmp"
        short.mkdir(mode=0o700, exist_ok=True)
        for name in ("TMPDIR", "TMP", "TEMP", "RUNNER_TEMP"):
            os.environ[name] = str(short)
        tempfile.tempdir = None
        print(f"TMPDIR={short}, for the names of Unix sockets", flush=True)
    if len(tempfile.gettempdir()) > 50:
        raise SystemExit(f"{tempfile.gettempdir()} is too long for the names of Unix sockets")
    share = home / ".local/share"
    if own:
        share.mkdir(parents=True, exist_ok=True)
        # Its parent is the folder of this run, which Workjet leaves at 775.
        for folder in (home.parent, home, share.parent, share):
            if folder.stat().st_mode & 0o022:
                print(f"{folder}: mode {folder.stat().st_mode & 0o777:o}, set to 755", flush=True)
                folder.chmod(0o755)
    for folder in (share, *share.parents):
        if folder.exists() and folder.stat().st_mode & 0o022:
            raise SystemExit(f"others may write to {folder} (mode {folder.stat().st_mode & 0o7777:o})")


def prepare_machine():
    # As on GitHub's runners. With 0002, which Ubuntu gives its users, a fresh
    # home folder gets a ~/.local that greppy rightly keeps no proofs in.
    os.umask(0o022)
    check_folders()
    target = pathlib.Path(os.environ.setdefault("CARGO_TARGET_DIR", str(pathlib.Path("target").resolve())))
    target.mkdir(parents=True, exist_ok=True)
    if not pathlib.Path("target").exists():
        # The workflows name programs below target/.
        with open(".git/info/exclude", "a", encoding="utf-8") as exclude:
            exclude.write("/target\n")
        pathlib.Path("target").symlink_to(target)
    os.environ["CARGO_NET_OFFLINE"] = "false"
    os.environ["CARGO_INSTALL_ROOT"] = str(target / "toolchains/cargo")
    cuda = [p for p in (os.environ.get("CUDA_HOME"), "/usr/local/cuda-12.5", "/usr/local/cuda-12.6") if p]
    cuda = next((p for p in cuda if pathlib.Path(p, "bin/nvcc").exists()), None)
    paths = [str(target / "toolchains/cargo/bin")]
    if cuda:
        os.environ["CUDA_HOME"] = os.environ["CUDA_PATH"] = cuda
        paths.append(f"{cuda}/bin")
    # The workflows say `python` and mean 3, as on GitHub's runners.
    names = target / "toolchains/names"
    names.mkdir(parents=True, exist_ok=True)
    python = names / "python"
    python.unlink(missing_ok=True)
    python.symlink_to(sys.executable)
    paths.insert(0, str(names))
    os.environ["PATH"] = os.pathsep.join(paths + [os.environ["PATH"]])
    # clang looks only beside the newest GCC, which may be installed without C++.
    headers = sorted(pathlib.Path("/usr/include/c++").glob("*"), key=lambda p: [int(n) for n in re.findall(r"\d+", p.name)])
    if headers and "BINDGEN_EXTRA_CLANG_ARGS" not in os.environ:
        machine = next(pathlib.Path("/usr/include").glob(f"*-linux-gnu/c++/{headers[-1].name}"), headers[-1])
        os.environ["BINDGEN_EXTRA_CLANG_ARGS"] = f"-I{headers[-1]} -I{machine}"
    return target


def clean_own_crates():
    """The target directory outlives the checkout. Dependencies may be reused;
    our own crates are always built from the commit under test."""
    for manifest in ("Cargo.toml", "crates/web-runtime/Cargo.toml"):
        subprocess.run(["cargo", "clean", "--workspace", "--manifest-path", manifest], check=True)


def digest(path):
    with open(path, "rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest() if hasattr(hashlib, "file_digest") \
            else hashlib.sha256(file.read()).hexdigest()


def restore_models(target):
    """The models are kept beside the build cache; the workflow checks every digest."""
    kept = target / "model-assets"
    assets = json.loads(pathlib.Path("crates/cli/assets/MODEL_ASSETS.json").read_text())["assets"]
    if not all((kept / a["sha256"]).is_file() for a in assets):
        subprocess.run(["tools/fetch_model_assets.sh"], check=True)
        kept.mkdir(exist_ok=True)
        for asset in assets:
            shutil.copyfile(asset["dest"], kept / asset["sha256"])
    for asset in assets:
        shutil.copyfile(kept / asset["sha256"], asset["dest"])


def codeql(target, language):
    folder = target / "toolchains" / f"codeql-{CODEQL_SHA256[:12]}"
    program = folder / "codeql/codeql"
    if not (folder / "complete").exists():
        shutil.rmtree(folder, ignore_errors=True)
        folder.mkdir(parents=True)
        archive = folder / "bundle.tar.gz"
        subprocess.run(["curl", "--proto", "=https", "--tlsv1.2", "--fail", "--location", "--silent",
                        "--show-error", "--output", str(archive), CODEQL_URL], check=True)
        if digest(archive) != CODEQL_SHA256:
            raise SystemExit("the CodeQL bundle has the wrong digest")
        with tarfile.open(archive) as bundle:
            bundle.extractall(folder, filter="data") if hasattr(tarfile, "data_filter") else bundle.extractall(folder)
        archive.unlink()
        (folder / "complete").touch()
    work = pathlib.Path(tempfile.mkdtemp(prefix="codeql-"))
    report = work / "report.sarif"
    records = [execute(f"CodeQL {language}: extract", [
        str(program), "database", "create", str(work / "database"), f"--language={language}",
        "--build-mode=none", "--source-root=."], {})]
    if records[0]["exit"] == 0:
        records.append(execute(f"CodeQL {language}: analyze", [
            str(program), "database", "analyze", str(work / "database"),
            f"codeql/{language}-queries:codeql-suites/{language}-code-scanning.qls",
            "--format=sarif-latest", f"--output={report}", f"--sarif-category=/language:{language}"], {}))
    if records[-1]["exit"] == 0:
        # As on GitHub, the check is the finished analysis; findings are listed.
        results = [r for run in json.loads(report.read_text())["runs"] for r in run.get("results", [])]
        print(f"CodeQL {language}: {len(results)} findings")
        for result in results:
            place = result["locations"][0]["physicalLocation"]
            print(f"  {result['ruleId']} {place['artifactLocation']['uri']}:{place.get('region', {}).get('startLine')}")
        records[-1]["findings"] = len(results)
    return records


def foreign_packages(span):
    """The packages with a source that differ between the lock files of `span`."""
    def show(*command):
        return subprocess.check_output(["git", *command], text=True)

    base, head = show("merge-base", *span.split("...")).strip(), span.split("...")[1]
    different = []
    for path in show("diff", "--name-only", base, head, "--", "*Cargo.lock").splitlines():
        sides = []
        for side in (base, head):
            known = show("ls-tree", "--name-only", side, "--", path)
            blocks = show("show", f"{side}:{path}").split("[[package]]")[1:] if known else []
            # Name, version, source and checksum; the lists of who needs whom follow from them.
            sides.append({tuple(re.findall(r'^(?:name|version|source|checksum) = "(.*)"$', block, re.M))
                          for block in blocks if re.search(r"^source = ", block, re.M)})
        different += sorted(sides[0] ^ sides[1])
    return different


def dependency_review(commit):
    """What dependency-review-action does with `fail-on-severity: high`.

    GitHub answers only a signed-in caller, so this one runs where `gh` is.
    """
    answer = subprocess.check_output(["gh", "api", "--include",
                                      f"repos/{REPOSITORY}/dependency-graph/compare/main...{commit}"], text=True)
    headers, body = answer.replace("\r\n", "\n").split("\n\n", 1)
    warnings = re.search(r"^x-github-dependency-graph-snapshot-warnings:[ \t]*(\S.*)$", headers, re.I | re.M)
    changes = json.loads(body)
    added = [c for c in changes if c["change_type"] == "added" and c.get("scope", "unknown") == "runtime"]
    bad = [c for c in added if any(v["severity"] in ("high", "critical") for v in c.get("vulnerabilities", []))]
    print(f"{len(changes)} dependency changes, {len(added)} added at run time, {len(bad)} with a high or critical advisory")
    for change in bad:
        print(f"  {change['name']} {change['version']} in {change['manifest']}")
    if warnings:
        print("GitHub has no complete dependency graph for this commit")
    # For a commit that it does not know or has not read yet, GitHub answers with
    # an empty list as well. That is no review if a lock file has another package
    # of a registry or repository; those of this repository GitHub never lists.
    unread = not changes and foreign_packages(f"origin/main...{commit}")
    if unread:
        print(f"GitHub lists no change, but a Cargo.lock has: it has not read this commit yet: {unread[:5]}")
    return [{"step": "dependency review", "exit": int(bool(bad or warnings or unread)), "seconds": 0}]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("gate", choices=[*JOBS, *SPECIAL])
    parser.add_argument("commit")
    parser.add_argument("--list", action="store_true", help="print the commands without running them")
    args = parser.parse_args()
    context = {
        "runner.os": "Linux", "runner.arch": "X64", "github.sha": args.commit,
        "github.workspace": os.getcwd(), "runner.temp": os.environ.get("RUNNER_TEMP", tempfile.gettempdir()),
    }
    if args.list:
        for name, script, environment in job_steps(args.gate, context):
            print(f"--- {name}\n{script if script is not None else '(tool of the machine)'}")
        return 0
    bind_source(args.commit)
    target = None if args.gate == "dependency-review" else prepare_machine()
    os.environ["GITHUB_SHA"] = args.commit
    os.environ["GITHUB_WORKSPACE"] = context["github.workspace"]
    context["runner.temp"] = os.environ.setdefault("RUNNER_TEMP", tempfile.gettempdir())
    if args.gate in SPECIAL:
        title = SPECIAL[args.gate]
        records = dependency_review(args.commit) if args.gate == "dependency-review" \
            else codeql(target, args.gate.removeprefix("codeql-"))
    else:
        title, _, _, tools = JOBS[args.gate]
        missing = [tool for tool in tools if not shutil.which(tool)]
        if missing:
            raise SystemExit(f"this machine has no {', '.join(missing)}")
        if args.gate != "rustsec":
            clean_own_crates()
        if args.gate == "real-assets":
            restore_models(target)
        records = []
        for name, script, environment in job_steps(args.gate, context):
            if script is not None and script.strip():
                records.append(execute(name, ["bash", "-eo", "pipefail", "-c", script], environment))
        if args.gate != "rustsec":
            clean_own_crates()  # up to 20 GiB that no later job may use
    check_clean("after the gate")
    failed = [r["step"] for r in records if r["exit"]]
    print("\nGATE " + json.dumps({"context": title, "commit": args.commit,
                                  "passed": bool(records) and not failed, "failed": failed, "steps": records}))
    return int(bool(failed) or not records)


if __name__ == "__main__":
    sys.exit(main())
