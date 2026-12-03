#!/usr/bin/env python3
"""Membuat NectarLink.app hasil build-dmg.sh benar-benar mandiri.

macdeployqt dari Qt versi Homebrew meninggalkan tiga masalah, karena Qt di
Homebrew terpecah ke banyak paket:

1. Program utama masih mencari pustaka di /opt/homebrew/lib lebih dulu, jadi
   Qt milik Homebrew bisa ikut termuat di samping Qt di dalam app.
2. Sebagian pustaka masih merujuk ke Homebrew dengan path absolut.
3. Ada plugin untuk modul yang tidak dipakai app, yang framework-nya tidak
   ikut disalin.

Skrip ini memperbaiki ketiganya, lalu melaporkan apa yang masih tersisa.

Pemakaian:
    python3 fix_macos_bundle.py /path/ke/NectarLink.app          # perbaiki
    python3 fix_macos_bundle.py --check /path/ke/NectarLink.app  # periksa saja
"""

import os
import re
import shutil
import subprocess
import sys

OUTSIDE = ("/opt/homebrew", "/usr/local")
MAGIC = {b"\xcf\xfa\xed\xfe", b"\xca\xfe\xba\xbe", b"\xfe\xed\xfa\xcf", b"\xbe\xba\xfe\xca"}
FRAMEWORK = re.compile(r"([^/]+\.framework)/(.*)$")


def run(*args):
    return subprocess.run(args, capture_output=True, text=True, check=False)


def is_macho(path):
    if os.path.islink(path) or not os.path.isfile(path):
        return False
    try:
        with open(path, "rb") as handle:
            return handle.read(4) in MAGIC
    except OSError:
        return False


def macho_files(app):
    for root, _dirs, files in os.walk(os.path.join(app, "Contents")):
        for name in files:
            path = os.path.join(root, name)
            if is_macho(path):
                yield path


def own_id(path):
    lines = run("otool", "-D", path).stdout.splitlines()
    return lines[1].strip() if len(lines) > 1 else None


def dependencies(path):
    ident = own_id(path)
    deps = []
    for line in run("otool", "-L", path).stdout.splitlines()[1:]:
        dep = line.strip().split(" (compatibility")[0]
        if dep and dep != ident:
            deps.append(dep)
    return deps


def rpaths(path):
    found, lines = [], run("otool", "-l", path).stdout.splitlines()
    for index, line in enumerate(lines):
        if "LC_RPATH" in line:
            for follow in lines[index + 1 : index + 4]:
                if follow.strip().startswith("path "):
                    found.append(follow.strip().split(" ")[1])
    return found


def inside(frameworks, dep):
    """Path di dalam Frameworks/ yang seharusnya memuat `dep`."""
    match = FRAMEWORK.search(dep)
    if match:
        return os.path.join(frameworks, match.group(1), match.group(2)), match.group(1)
    return os.path.join(frameworks, os.path.basename(dep)), None


def copy_in(frameworks, dep, framework_name):
    """Menyalin pustaka dari luar ke dalam app; mengembalikan file Mach-O baru."""
    if framework_name:
        source = dep[: dep.index(framework_name)] + framework_name
        target = os.path.join(frameworks, framework_name)
        shutil.copytree(os.path.realpath(source), target, symlinks=True)
        for root, dirs, _files in os.walk(target):
            for name in list(dirs):
                if name == "Headers":
                    shutil.rmtree(os.path.join(root, name), ignore_errors=True)
                    dirs.remove(name)
        for root, _dirs, files in os.walk(target):
            for name in files:
                if name == "Headers" and os.path.islink(os.path.join(root, name)):
                    os.unlink(os.path.join(root, name))
        return [path for path in (os.path.join(r, n) for r, _d, f in os.walk(target) for n in f) if is_macho(path)]
    target = os.path.join(frameworks, os.path.basename(dep))
    shutil.copy2(os.path.realpath(dep), target)
    os.chmod(target, 0o755)
    return [target]


def audit(app):
    frameworks = os.path.join(app, "Contents", "Frameworks")
    absolute, missing, outside_rpaths = [], [], []
    for path in macho_files(app):
        rel = os.path.relpath(path, app)
        for dep in dependencies(path):
            if dep.startswith(OUTSIDE):
                absolute.append((rel, dep))
            elif dep.startswith("@rpath/"):
                target, _ = inside(frameworks, dep[len("@rpath/") :])
                if not os.path.exists(target):
                    missing.append((rel, dep))
        if "/Contents/MacOS/" in path:
            outside_rpaths += [(rel, r) for r in rpaths(path) if r.startswith(OUTSIDE)]
    return absolute, missing, outside_rpaths


def fix(app):
    frameworks = os.path.join(app, "Contents", "Frameworks")
    prefix = "@executable_path/../Frameworks/"
    changed = copied = removed = 0

    # 1. Program di Contents/MacOS mencari pustaka di dalam app saja.
    macos = os.path.join(app, "Contents", "MacOS")
    for name in os.listdir(macos):
        path = os.path.join(macos, name)
        if not is_macho(path):
            continue
        current = rpaths(path)
        for rpath in current:
            if rpath.startswith(OUTSIDE):
                run("install_name_tool", "-delete_rpath", rpath, path)
                changed += 1
        if "@executable_path/../Frameworks" not in current:
            run("install_name_tool", "-add_rpath", "@executable_path/../Frameworks", path)
            changed += 1

    # 2. Rujukan absolut ke luar diarahkan ke dalam app (disalin bila belum ada).
    queue, seen = list(macho_files(app)), set()
    while queue:
        path = queue.pop()
        if path in seen or not os.path.exists(path):
            continue
        seen.add(path)
        for dep in dependencies(path):
            if not dep.startswith(OUTSIDE):
                continue
            target, framework_name = inside(frameworks, dep)
            if not os.path.exists(target):
                if not os.path.exists(os.path.realpath(dep)):
                    # Pustaka pihak ketiga yang tidak terpasang di sini (klien
                    # PostgreSQL, ODBC, Mimer untuk plugin basis data Qt): plugin
                    # itu memang tidak bisa dipakai, jadi dibuang. Selain plugin
                    # dibiarkan, supaya muncul di laporan.
                    if "/Contents/PlugIns/" in path:
                        os.unlink(path)
                        removed += 1
                        break
                    continue
                queue += copy_in(frameworks, dep, framework_name)
                copied += 1
            run("install_name_tool", "-change", dep, prefix + os.path.relpath(target, frameworks), path)
            changed += 1

    # 3. Plugin yang butuh framework yang tidak ada: modul yang tak dipakai app.
    for path in list(macho_files(app)):
        if "/Contents/PlugIns/" not in path:
            continue
        for dep in dependencies(path):
            if dep.startswith("@rpath/") and not os.path.exists(inside(frameworks, dep[len("@rpath/") :])[0]):
                os.unlink(path)
                removed += 1
                break

    # 4. Symlink yang kini menggantung.
    dangling = 0
    for root, dirs, files in os.walk(app):
        for name in dirs + files:
            path = os.path.join(root, name)
            if os.path.islink(path) and not os.path.exists(path):
                os.unlink(path)
                dangling += 1
    return changed, copied, removed, dangling


def report(app):
    absolute, missing, outside_rpaths = audit(app)
    print(f"rujukan absolut ke luar app : {len(absolute)}")
    for rel, dep in absolute[:8]:
        print(f"   {rel} -> {dep}")
    print(f"framework dirujuk tapi tak ada: {len(missing)}")
    for rel, dep in missing[:8]:
        print(f"   {rel} -> {dep}")
    print(f"rpath program ke luar app   : {len(outside_rpaths)}")
    for rel, rpath in outside_rpaths:
        print(f"   {rel} -> {rpath}")
    return not (absolute or missing or outside_rpaths)


def main():
    args = [a for a in sys.argv[1:] if a != "--check"]
    if len(args) != 1 or not os.path.isdir(os.path.join(args[0], "Contents")):
        print(__doc__)
        return 2
    app = args[0].rstrip("/")
    if "--check" not in sys.argv:
        changed, copied, removed, dangling = fix(app)
        print(f"diubah: {changed} rujukan, disalin: {copied} pustaka, dibuang: {removed} plugin, {dangling} symlink")
    return 0 if report(app) else 1


if __name__ == "__main__":
    sys.exit(main())
