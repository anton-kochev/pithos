"""Opt-in WT-03 Docker bind-mount check, using only newly generated fixtures."""
import argparse
from dataclasses import replace
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import secrets
import subprocess
import sys
import tempfile

import host_baseline as base
import selected_staging as selected


IMAGE = "ghcr.io/anton-kochev/pithos:base"
GUEST = Path(__file__).with_name("private_docker_guest.py")


def isolate_cli_config(connection, fixture):
    # Docker can otherwise inject proxy settings from the user's CLI config into
    # a newly created container. The selected local socket does not need them.
    directory = fixture.root / "empty-docker-config"
    directory.mkdir(mode=0o700)
    return replace(connection, environment={**connection.environment, "DOCKER_CONFIG": str(directory)})


def reference(control):
    fields = ("branch", "head", "staged", "index_flags", "status", "cached_diff", "diff")

    def view():
        snap = base.snapshot(control)
        return {**{k: snap[k] for k in fields}, "tree": base.fixture_git(control, "write-tree").strip()}

    index = hashlib.sha256((control.git_dir / "index").read_bytes()).hexdigest()
    objects = sorted(base.fixture_git(control, "cat-file", "--batch-all-objects", "--batch-check=%(objectname)").splitlines())
    before = view()
    base.fixture_git(control, "add", "--", "plain.txt")
    after = view()
    base.require(before["tree"] != after["tree"], "Invalid fixture: expected an unstaged hunk")
    return {"index_sha256": index, "objects": objects, "before": before, "after": after}


def verify_guest(report, expected, pointer, uid, gid):
    base.require(report["pointer"] == pointer and report["admin_visible"] is False, "Original linked metadata visible or pointer changed")
    base.require((report["uid"], report["gid"]) == (uid, gid), "Unexpected container identity")
    mounts = report["mounts"]
    base.require(all(mounts[path]["mode"] == "ro" for path in ("/wt-work", "/wt-seed"))
                 and mounts["/wt-private"] == {"mode": "rw", "type": "tmpfs"}, "Unexpected container mount mode or storage")
    base.require(report["git"] == expected, "Container Git view differs from the independent private control")


def create_args(fixture, seed, image_id, uid, gid):
    work = fixture.linked[0].path
    private = seed.git_dir
    base.require(seed.path == work and private == seed.common_dir and private.name == ".git"
                 and private.parent.parent == fixture.root and private.parent.name.startswith("selected-stage-")
                 and work.parent == fixture.root, "Expected the selected synthetic checkout and private Git seed")
    base.require(re.fullmatch(r"sha256:[a-f0-9]{64}", image_id) and uid > 0 and gid >= 0,
                 "Expected a local immutable image ID and non-root host user")
    args = ["create", "--pull=never", "--read-only", "--network=none", "--cap-drop=ALL", "--no-healthcheck",
            "--security-opt=no-new-privileges", f"--user={uid}:{gid}", "--pids-limit=64", "--memory=256m",
            "--tmpfs=/wt-private:rw,nosuid,nodev,noexec,size=32m,mode=1777"]
    for path, dest in ((work, "/wt-work"), (private, "/wt-seed")):
        base.require(path.resolve(strict=True) == path and path.is_dir() and not any(c in str(path) for c in ',"\r\n'),
                     "Expected a canonical fixture bind source without CSV delimiters")
        args.extend(["--mount", f"type=bind,src={path},dst={dest},readonly"])
    return [*args, "--workdir=/wt-work", "--entrypoint=/usr/bin/python3", image_id,
            "-I", "-B", "-c", GUEST.read_text()]


def verify_binds(mounts, work, seed, *, effective=False):
    expected = {"/wt-work": str(work), "/wt-seed": str(seed)}
    for m in mounts:
        dest = m.get("Destination" if effective else "Target")
        source = expected.pop(dest, None)
        base.require(source is not None and m.get("Type") == "bind"
                     and (m.get("Source") == source or sys.platform == "darwin" and m.get("Source") == "/host_mnt" + source)
                     and (m.get("RW") is False if effective else m.get("ReadOnly") is True),
                     "Unexpected Docker bind source, destination or mode")
    base.require(not expected, "Expected fixture bind missing")


def launch(connection, fixture, seed, image_id, uid, gid, report):
    def query(*args):
        connection.recheck()
        return connection.query(*args)

    args = create_args(fixture, seed, image_id, uid, gid)
    name = "pithos-private-view-" + secrets.token_hex(8)
    report["container_name"] = name
    base.save(fixture, "private-docker", report)
    cid = query(args[0], "--name=" + name, *args[1:])
    base.require(re.fullmatch(r"[a-f0-9]{64}", cid), "No confirmed container ID; inspect the fixture before retrying")
    report["container_id"] = cid
    try:
        base.save(fixture, "private-docker", report)
        container, = json.loads(query("inspect", cid))
        host = container["HostConfig"]
        verify_binds(host["Mounts"], fixture.linked[0].path, seed.git_dir)
        base.require(not host.get("Binds") and not host.get("VolumesFrom"), "Unexpected Docker bind configuration")
        base.require(container["Id"] == cid and container["Image"] == image_id and container["State"]["Status"] == "created"
                     and container["Config"]["User"] == f"{uid}:{gid}" and not container["Config"].get("Volumes")
                     and host["NetworkMode"] == "none" and host["ReadonlyRootfs"] and not host["Privileged"]
                     and set(host["Tmpfs"]) == {"/wt-private"}, "Unexpected container isolation settings")
        effective = container["Mounts"]
        tmpfs = [m for m in effective if m.get("Type") == "tmpfs"]
        base.require(not tmpfs or (len(tmpfs) == 1 and tmpfs[0].get("Destination") == "/wt-private"
                                   and tmpfs[0].get("RW") is True), "Unexpected resolved tmpfs")
        verify_binds([m for m in effective if m.get("Type") != "tmpfs"], fixture.linked[0].path, seed.git_dir, effective=True)
        report.update(binds=host["Mounts"], resolved_mounts=effective)
        output = query("start", "-a", cid)
        state = json.loads(query("inspect", "--format", "{{json .State}}", cid))
        base.require(state["Status"] == "exited" and state["ExitCode"] == 0 and not state["OOMKilled"],
                     "Container did not finish the check successfully")
        report["guest"] = json.loads(output)
    except (Exception, KeyboardInterrupt) as error:
        report["launch_error"] = str(error) or type(error).__name__
        raise
    finally:
        # Never look up or remove containers by name, image or mount. An ambiguous
        # create or changed daemon needs inspection, not cleanup against a guess.
        base.require(query("rm", "-f", cid) == cid, "Removal of the fixture container not confirmed")
        report["container_removed"] = True


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, ensure_ascii=True).encode("ascii")).hexdigest()


def check(connection, fixture, image_id, report):
    target, sibling = fixture.linked
    selection = selected.pin(fixture, 0)
    (sibling.path / "sibling-only").write_text("not in the selected fixture history or index\n")
    base.fixture_git(sibling, "add", "--", "sibling-only")
    sibling_blob = base.fixture_git(sibling, "rev-parse", ":sibling-only").strip()
    seed = selected.materialize(fixture, selection)
    control = selected.materialize(fixture, selection)
    expected = reference(control)
    base.require(sibling_blob not in expected["objects"], "Unexpected sibling-only object in control")
    report.update(expected=expected, sibling_blob=sibling_blob)

    def fingerprints():
        return {r.git_dir.name + ":" + r.path.name: digest(base.snapshot(r)) for r in
                (fixture.primary, fixture.ordinary, target, sibling, seed)}

    def postcheck():
        report["after"] = fingerprints()
        report["preservation"] = "unchanged" if report["before"] == report["after"] else "changed"

    report.update(before=fingerprints(), preservation="unverified")
    try:
        launch(connection, fixture, seed, image_id, os.geteuid(), os.getegid(), report)
    except (Exception, KeyboardInterrupt):
        if report.get("container_removed") is True:
            try:
                postcheck()
            except (Exception, KeyboardInterrupt) as error:
                report["postcheck_error"] = str(error) or type(error).__name__
        raise
    postcheck()
    base.require(report["preservation"] == "unchanged", "Source checkout or private seed changed; inspect the fixture")
    verify_guest(report["guest"], expected, target.registration[0][1].decode(), os.geteuid(), os.getegid())


def main():
    argparse.ArgumentParser(description=__doc__).parse_args()
    root = None
    fixture = None
    report = {"platform": platform.platform(), "completed": False}
    try:
        connection = base.select_docker(dict(os.environ))
        base.require(os.geteuid() != 0, "Use a non-root host account, not sudo")
        connection.recheck()
        image, = json.loads(connection.query("image", "inspect", IMAGE))
        base.require(image["Os"] == "linux" and not image["Config"].get("Volumes"), "Expected a local Linux base without volumes")
        image_id = image["Id"]
        sources = ("capture_window.py", "host_baseline.py", "observer.ts", "private_docker.py",
                   "private_docker_guest.py", "private_staging.py", "selected_staging.py")
        report.update(image=image_id, daemon=connection.daemon,
                      source_sha256={n: hashlib.sha256(GUEST.with_name(n).read_bytes()).hexdigest() for n in sources})
        root = Path(tempfile.mkdtemp(prefix="pithos-private-view-", dir=Path.home())).resolve()
        print(f"Disposable fixture retained at {root}", flush=True)
        fixture = base.prepare(root)
        check(isolate_cli_config(connection, fixture), fixture, image_id, report)
        report["completed"] = True
    except (RuntimeError, ValueError, KeyError, OSError, subprocess.SubprocessError, KeyboardInterrupt) as error:
        report["error"] = str(error) or type(error).__name__
        print(f"Docker private-view check incomplete: {report['error']}", file=sys.stderr)
    finally:
        if fixture is not None:
            base.save(fixture, "private-docker", report)
            print(f"Evidence: {root}/evidence/private-docker.json")
    if report["completed"]:
        print("PASS: private staging in Docker; source unchanged. No linked commit was created.")
    return 0 if report["completed"] else 1


if __name__ == "__main__":
    sys.exit(main())
