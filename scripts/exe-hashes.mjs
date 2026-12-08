#!/usr/bin/env node
// Records the SHA-256 of every program a release ships, as the user's machine
// will run it.
//
// A certification application reports `executable_sha256`: the hash of the
// running process's own file (the desktop shell, or `asaled` for the CLI). That
// is never the hash of an installer — a .dmg or a setup.exe wraps the program —
// so the installer hashes on the release page cannot answer "is this an official
// build?". This script opens each artifact the way an install would, finds the
// executables inside, and writes their hashes next to the artifacts:
//
//   node scripts/exe-hashes.mjs <artifacts-dir> <label>
//     -> <artifacts-dir>/executables-<label>.json
//        [{asset, path, sha256, size, chunk_size, chunks}]
//
// `chunks` is the SHA-256 of every `chunk_size`-byte slice of the program, in
// order (the last one may be shorter). It is what the server checks a
// certification challenge against: it asks a client for a few randomly chosen
// slices of its running executable and compares their hashes with this list —
// so answering takes the official program's bytes, not just its published
// whole-file hash.
//
// The release job attaches every executables-*.json to the GitHub release as an
// ordinary asset; once the release is published, asale-server reads them to mark
// a certification report as matching an official build.
//
// Run on the build runner itself, right after the artifacts are collected:
// each platform's formats need that platform's tools (hdiutil, msiexec,
// dpkg-deb), and a tag's three runners never meet in one place before the
// upload. Best-effort throughout — an artifact that cannot be opened costs the
// automatic comparison for that platform, never the release, so problems are
// reported as CI warnings and the exit code stays 0.

import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import {
  chmodSync,
  closeSync,
  mkdtempSync,
  openSync,
  readSync,
  readdirSync,
  lstatSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, join, relative, resolve, sep } from "node:path";

/** Smaller than this is a helper (an uninstaller, a stub), not one of ours:
 *  both the shell and asaled are tens of megabytes. Keeps the list readable. */
const MIN_BYTES = 512 * 1024;

/** Libraries share the executables' magic numbers; never what current_exe() is. */
const LIBRARY_EXT = /\.(dll|so(\.\d+)*|dylib|node|sys|cat|mui)$/i;

const MAGIC = [
  "7f454c46", // ELF
  "feedface", "feedfacf", "cefaedfe", "cffaedfe", // Mach-O 32/64, both byte orders
  "cafebabe", // Mach-O universal (fat)
];

const warn = (msg) => console.log(`::warning::exe-hashes: ${msg}`);

function run(cmd, argv, opts = {}) {
  return execFileSync(cmd, argv, { stdio: ["ignore", "pipe", "pipe"], maxBuffer: 64 << 20, ...opts });
}

function isExecutable(file) {
  const fd = openSync(file, "r");
  try {
    const head = Buffer.alloc(4);
    if (readSync(fd, head, 0, 4, 0) < 4) return false;
    const hex = head.toString("hex");
    if (MAGIC.includes(hex)) return true;
    return head[0] === 0x4d && head[1] === 0x5a; // PE: "MZ"
  } finally {
    closeSync(fd);
  }
}

/** Slice size for `chunks`. Fixed: the server and the client both assume it
 *  only through the value written next to the list, but changing it makes old
 *  and new manifests differ for no reason. */
const CHUNK_BYTES = 64 * 1024;

/** `{sha256, size, chunk_size, chunks}` of one file, in a single pass. */
function hashFile(file) {
  const whole = createHash("sha256");
  const chunks = [];
  const buf = Buffer.alloc(CHUNK_BYTES);
  let size = 0;
  const fd = openSync(file, "r");
  try {
    for (;;) {
      // Fill a whole slice before hashing it: a short read is not the end.
      let got = 0;
      while (got < CHUNK_BYTES) {
        const n = readSync(fd, buf, got, CHUNK_BYTES - got, size + got);
        if (n === 0) break;
        got += n;
      }
      if (got === 0) break;
      const slice = buf.subarray(0, got);
      whole.update(slice);
      chunks.push(createHash("sha256").update(slice).digest("hex"));
      size += got;
      if (got < CHUNK_BYTES) break;
    }
  } finally {
    closeSync(fd);
  }
  return { sha256: whole.digest("hex"), size, chunk_size: CHUNK_BYTES, chunks };
}

/** Every regular file under `root`, symlinks not followed (an .app or an
 *  AppImage links into itself). */
function* walk(root) {
  for (const e of readdirSync(root, { withFileTypes: true })) {
    const p = join(root, e.name);
    if (e.isSymbolicLink()) continue;
    if (e.isDirectory()) yield* walk(p);
    else if (e.isFile()) yield p;
  }
}

async function scan(root, asset, out) {
  for (const file of walk(root)) {
    if (LIBRARY_EXT.test(file)) continue;
    if (lstatSync(file).size < MIN_BYTES) continue;
    if (!isExecutable(file)) continue;
    out.push({ asset, path: relative(root, file).split(sep).join("/"), ...hashFile(file) });
  }
}

function sevenZip() {
  for (const c of ["7z", "C:\\Program Files\\7-Zip\\7z.exe"]) {
    try {
      run(c, ["i"]);
      return c;
    } catch {}
  }
  return null;
}

/** Opens one artifact into `dir` (or returns a directory to scan in place). */
function open(file, dir) {
  const name = basename(file);
  if (/\.tar\.gz$/.test(name)) {
    run("tar", ["-xzf", file, "-C", dir]);
    return { root: dir };
  }
  if (/\.zip$/.test(name)) {
    const z = sevenZip();
    if (z) run(z, ["x", "-y", `-o${dir}`, file]);
    else if (process.platform === "linux") run("unzip", ["-q", file, "-d", dir]);
    else run("tar", ["-xf", file, "-C", dir]); // bsdtar on macOS and Windows reads zip
    return { root: dir };
  }
  if (/\.dmg$/.test(name)) {
    const mnt = join(dir, "mnt");
    run("hdiutil", ["attach", "-readonly", "-nobrowse", "-noautoopen", "-mountpoint", mnt, file]);
    return { root: mnt, close: () => run("hdiutil", ["detach", mnt, "-force"]) };
  }
  if (/\.deb$/.test(name)) {
    run("dpkg-deb", ["-x", file, dir]);
    return { root: dir };
  }
  if (/\.AppImage$/.test(name)) {
    // Extracting needs no FUSE; it unpacks into ./squashfs-root of the cwd.
    chmodSync(file, 0o755);
    run(resolve(file), ["--appimage-extract"], { cwd: dir });
    return { root: join(dir, "squashfs-root") };
  }
  if (/\.rpm$/.test(name)) {
    run("sh", ["-c", 'rpm2cpio "$0" | cpio -idm --quiet', resolve(file)], { cwd: dir });
    return { root: dir };
  }
  if (/\.msi$/.test(name)) {
    // An administrative install: the files, laid out as installed, nothing registered.
    run("msiexec", ["/a", resolve(file), "/qn", `TARGETDIR=${resolve(dir)}`]);
    return { root: dir };
  }
  if (/-setup\.exe$/.test(name)) {
    const z = sevenZip();
    if (!z) throw new Error("7-Zip is needed to open an NSIS installer");
    run(z, ["x", "-y", `-o${dir}`, file]);
    return { root: dir };
  }
  return null;
}

async function main() {
  const [dirArg, label] = process.argv.slice(2);
  if (!dirArg || !label || !/^[A-Za-z0-9._-]+$/.test(label)) {
    console.error("usage: exe-hashes.mjs <artifacts-dir> <label>");
    process.exit(2);
  }
  const dir = resolve(dirArg);
  const out = [];

  for (const name of readdirSync(dir).sort()) {
    const file = join(dir, name);
    if (!lstatSync(file).isFile() || name.endsWith(".sig") || name.startsWith("executables-")) continue;

    // A bare program shipped as-is (the Windows portable build).
    if (/\.exe$/i.test(name) && !/-setup\.exe$/i.test(name)) {
      if (isExecutable(file)) out.push({ asset: name, path: name, ...hashFile(file) });
      continue;
    }

    const work = mkdtempSync(join(tmpdir(), "exe-hashes-"));
    let opened = null;
    try {
      opened = open(file, work);
      if (!opened) continue; // not a format that carries a program
      const before = out.length;
      await scan(opened.root, name, out);
      if (out.length === before) warn(`no executable found inside ${name}`);
    } catch (err) {
      const detail = err?.stderr?.toString().trim() || err?.message || String(err);
      warn(`could not open ${name}: ${detail.split("\n")[0]}`);
    } finally {
      try {
        opened?.close?.();
      } catch (err) {
        warn(`could not close ${name}: ${err?.message ?? err}`);
      }
      rmSync(work, { recursive: true, force: true });
    }
  }

  const target = join(dir, `executables-${label}.json`);
  writeFileSync(target, JSON.stringify(out) + "\n");
  console.log(`exe-hashes: ${out.length} executables -> ${basename(target)}`);
  for (const e of out) console.log(`  ${e.sha256.slice(0, 12)}…  ${e.asset} :: ${e.path}`);
}

main().catch((err) => {
  // Never fail the build over this; say so loudly instead.
  warn(err?.stack || String(err));
  process.exit(0);
});
