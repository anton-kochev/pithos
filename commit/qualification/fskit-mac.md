# Mac scratch test: can Docker see edits through FSKit?

Run this in **Mac Terminal**, not in Pi. This test forwards text files, not a repository. The unfiltered Apple sample must never be mounted on your checkout. Neither macFUSE nor a kernel extension is needed. The runner does not enable extensions, change Docker settings, pull an image, or run Git.

### 1. Check prerequisites before enabling anything

**Check the signing team first.** Building even a local copy of this sample requires a development profile that allows the [FSKit Module entitlement](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.fskit.fsmodule.md). Xcode's free **Personal Team** cannot issue one. If you already have permission to use an eligible paid Apple Developer Program team for this test, select it under **Signing & Capabilities → Team** for both the app and its extension. Otherwise stop here: no need to change the bundle ID, buy a membership, or run the Docker probe. See [Apple's macOS capability table](https://developer.apple.com/help/account/reference/supported-capabilities-macos).

You need macOS 26 or later, full Xcode 26 or later, Python 3, and your existing local Docker Desktop with the trusted `ghcr.io/anton-kochev/pithos:base` image cached. Check `sw_vers -productVersion`, `xcodebuild -version`, and `python3 --version` in Terminal. Use your normal user account. In bash or zsh, check the cached image on the **local** Desktop daemon before building the sample:

```sh
sock="$HOME/.docker/run/docker.sock"
[ -S "$sock" ] || sock=/var/run/docker.sock
env -u DOCKER_CONTEXT -u DOCKER_HOST docker --host "unix://$sock" info --format '{{.OperatingSystem}}'
env -u DOCKER_CONTEXT -u DOCKER_HOST docker --host "unix://$sock" image inspect --format '{{.Id}}' ghcr.io/anton-kochev/pithos:base
```

Expect `Docker Desktop` and the ID of your trusted local base image. If a prerequisite is missing, stop and report which one; don't install another driver or change your Mac's security settings.

**Verify the tools before enabling the extension.** From the Pithos source directory in your trusted host shell, make a **fresh** private copy outside all Pi mounts. Don't use a copy from an earlier handoff.

```sh
tools=$(mktemp -d "$HOME/pithos-fskit-tools.XXXXXX") &&
cp commit/qualification/{fskit_peer.py,fskit_transport.py,host_baseline.py} "$tools/" &&
(cd "$tools" && shasum -a 256 fskit_peer.py fskit_transport.py host_baseline.py | shasum -a 256)
```

Compare the aggregate SHA-256 with the current handoff. If they differ, stop. Don't execute the mounted source directly. Keep this Terminal tab for step 3.

### 2. Build the sample with one observation

1. Download [Apple's **Building a passthrough file system** sample](https://developer.apple.com/documentation/fskit/building-a-passthrough-file-system) using the **Download** button. Keep the reviewed sample, Xcode build products, the tools below and the new scratch directory outside **all** Pi bind mounts. Nothing needs to go into `/src/api`.
2. In your private copy, open `PassthroughFSVolume+FSVolumeOperations.swift`. In the extension's **create-item callback** (not lookup or enumeration), add the following diagnostic. `name` below means the callback's `FSFileName` argument; use its local parameter name. Add `import OSLog` at file scope if needed. This records only a generated guest filename, not file contents. Without it, identical files in Docker and on the Mac would not tell us which filesystem actually received the request.

   ```swift
   if let marker = name.string, marker.hasPrefix("pithos-guest-") {
       Logger(subsystem: "dev.pithos.qualification.fskit", category: "create")
           .notice("\(marker, privacy: .public)")
   }
   ```

3. Build and run the sample app in Xcode. Locate the built `.app` (in Products, **Show in Finder**); keep this build in place until the test finishes. In **System Settings → General → Login Items & Extensions → File System Extensions**, note the original setting, then enable **Passthrough file system** for this build. If the build, signing, or extension selection fails, stop there. Don't follow the sample's example of mounting Documents. The runner creates both directories itself.

### 3. Run the disposable test

Using the verified private copy from step 1, substitute the actual built app path (or drag the `.app` from Finder after `--app`). Keep the Mac awake, don't use the fixture from anywhere else, and use your existing Docker Desktop settings. The runner asks for the Desktop version, VM and file-sharing backend for the report. Tell it if the backend is fixed by the selected VM rather than guessing. Check **Resources → File sharing → Synchronized file shares** for the printed fixture path or an ancestor. The runner records your observation; it cannot detect synchronized shares independently. If it is covered or you can't tell, stop. Don't add a share or change the backend to get a pass.

```sh
(cd "$tools" && env -u DOCKER_HOST -u DOCKER_CONTEXT python3 -EsB fskit_transport.py \
    --app "/actual/path/to/the/built/sample.app")
```

The runner retains a new `~/pithos-fskit-run.*/report.json`. Only its `view` subdirectory goes into Docker, read-write; `backing` and the report stay on the Mac. The runner writes a random marker only in the new backing directory. Before it creates a container, the Mac must read the marker's exact contents through the mounted view. The runner checks both Docker mount inventories and starts the peer; the peer must then read the same marker before it writes anything. These checks cover this run, not later changes to the mount. The guest and host take turns creating, renaming, replacing and deleting a file. The other side opens the name again after each operation, without retrying a stale observation. The final check looks for the guest's unique create request in the Mac log from that specific extension build. No matching log means **inconclusive**, even if all eight file operations matched.

### 4. Settle and report

- If you enabled the extension but stopped **before any mount was requested** (for example, you never started the runner), restore its original setting now. No report is needed for that known pre-mount exit.
- If the runner reports the mount **unmounted** and the container **removed** or **not requested**, restore the original setting too.
- If either state is **unconfirmed**, still mounted/owned, or missing after an interruption, leave the fixture in place. Don't rerun, prune Docker, force-unmount, delete the directory, or disable an in-use extension. Send the error and the recorded states first. If you interrupt the process, its last saved report may predate the interruption.
- Share `report.json` for review (it contains local paths), plus whether the extension setting was restored. On a setup failure before the report exists, send the first error instead. A successful result would cover scratch-file transport on that Mac only, not `.git` isolation, both launchers, or permission to write a commit.
