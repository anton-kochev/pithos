"""Fixed synthetic Git workload, run in a disposable container, never in Pi."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess


def measure(work, seed, scratch, executable="/usr/bin/git"):
    private = scratch / "git"
    shutil.copytree(seed, private)
    env = dict(PATH="/usr/bin:/bin", LC_ALL="C", HOME=str(scratch), TMPDIR=str(scratch), GIT_CONFIG_NOSYSTEM="1",
               GIT_CONFIG_GLOBAL=os.devnull, GIT_ATTR_NOSYSTEM="1", GIT_OPTIONAL_LOCKS="0", GIT_DIR=str(private),
               GIT_COMMON_DIR=str(private), GIT_INDEX_FILE=str(private / "index"), GIT_WORK_TREE=str(work),
               GIT_OBJECT_DIRECTORY=str(private / "objects"))

    def git(*args):
        data = subprocess.check_output([executable, "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false",
                                        *args], cwd=work, env=env, timeout=10)
        return data.decode("utf-8")

    def view():
        return {"branch": git("symbolic-ref", "HEAD").strip(), "head": git("rev-parse", "HEAD").strip(),
                "staged": git("ls-files", "--stage", "-z"), "index_flags": git("ls-files", "-v", "-z"),
                "status": git("status", "--short"), "cached_diff": git("diff", "--cached", "--binary", "--no-ext-diff", "--no-textconv"),
                "diff": git("diff", "--binary", "--no-ext-diff", "--no-textconv"), "tree": git("write-tree").strip()}

    index = hashlib.sha256((private / "index").read_bytes()).hexdigest()
    objects = sorted(git("cat-file", "--batch-all-objects", "--batch-check=%(objectname)").splitlines())
    git("fsck", "--full", "--no-reflogs")
    before = view()
    git("add", "--", "plain.txt")
    return {"index_sha256": index, "objects": objects, "before": before, "after": view()}


if __name__ == "__main__":
    work, seed, scratch = map(Path, ("/wt-work", "/wt-seed", "/wt-private"))
    pointer = (work / ".git").read_text()
    mounts = {}
    for line in Path("/proc/self/mountinfo").read_text().splitlines():
        left, right = line.split(" - ", 1)
        fields = left.split()
        if fields[4] in (str(work), str(seed), str(scratch)):
            mounts[fields[4]] = {"mode": fields[5].split(",")[0], "type": right.split()[0]}
    print(json.dumps({"pointer": pointer, "admin_visible": os.path.lexists(pointer.removeprefix("gitdir: ").rstrip("\n")),
                      "uid": os.geteuid(), "gid": os.getegid(), "mounts": mounts,
                      "git": measure(work, seed, scratch)}))
