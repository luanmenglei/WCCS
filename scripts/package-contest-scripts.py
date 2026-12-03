"""Build the version 1 UTF-8 script manifest consumed by desktop maintenance."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import stat


def inputs(root):
    pending = [root]
    while pending:
        path = pending.pop()
        info = path.lstat()
        if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT:
            raise ValueError("Reparse points are not package inputs")
        if stat.S_ISDIR(info.st_mode):
            pending.extend(path.iterdir())
        elif path != root and stat.S_ISREG(info.st_mode):
            yield path
        else:
            raise ValueError("Expected a source directory containing regular files")


def build(source, package_id, version, configuration_version, runtime_tool_id,
          runtime_file_version, provenance, license_name):
    for value in (package_id, version, configuration_version, runtime_tool_id):
        if not re.fullmatch(r"[A-Za-z0-9_-]{1,80}", value):
            raise ValueError("IDs must use 1-80 ASCII letters, digits, _ or -")
    files = []
    names = {"manifest.json"}
    total = 0
    reserved = {"CON", "PRN", "AUX", "NUL"} | {
        f"{prefix}{n}" for prefix in ("COM", "LPT") for n in range(1, 10)
    }
    if any(value.upper() in reserved for value in (package_id, version)):
        raise ValueError("Package ID and version must be usable as Windows directories")
    source = Path(source)
    for path in inputs(source):
        relative = path.relative_to(source).as_posix()
        if (len(relative) > 200 or relative.lower() in names
                or any(not re.fullmatch(r"[A-Za-z0-9_.-]+", part)
                       or part.endswith(".")
                       or part.split(".")[0].upper() in reserved
                       for part in relative.split("/"))):
            raise ValueError(f"Unsupported Windows package path: {relative}")
        if len(files) >= 64:
            raise ValueError("Package exceeds 64 files or 128 KiB")
        with path.open("rb") as stream:
            raw = stream.read(128 * 1024 - total + 1)
        total += len(raw)
        if total > 128 * 1024:
            raise ValueError("Package exceeds 64 files or 128 KiB")
        files.append({"path": relative, "content": raw.decode("utf-8"),
                      "sha256": hashlib.sha256(raw).hexdigest()})
        names.add(relative.lower())
    if not files:
        raise ValueError("Package is empty")
    ordered = sorted(name + "/" for name in names)
    if any(child.startswith(parent) for parent, child in zip(ordered, ordered[1:])):
        raise ValueError("Package file also used as a directory")
    files.sort(key=lambda file: Path(file["path"]))
    for value, limit in ((runtime_file_version, 100), (provenance, 300), (license_name, 300)):
        if not value or len(value.encode("utf-8")) > limit:
            raise ValueError("Runtime version, source and license are required and bounded")
    return {"schema_version": 1, "id": package_id, "version": version,
            "configuration_version": configuration_version, "runtime_tool_id": runtime_tool_id,
            "runtime_file_version": runtime_file_version, "source": provenance,
            "license": license_name, "files": files}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("source-directory", "id", "version", "configuration-version",
                 "runtime-tool-id", "runtime-file-version", "source", "license", "output"):
        parser.add_argument("--" + name, required=True)
    args = parser.parse_args()
    manifest = build(args.source_directory, args.id, args.version, args.configuration_version,
                     args.runtime_tool_id, args.runtime_file_version, args.source, args.license)
    # Exclusive creation keeps a published version from being silently overwritten.
    with Path(args.output).open("x", encoding="utf-8", newline="\n") as target:
        json.dump(manifest, target, ensure_ascii=False, indent=2)
        target.write("\n")


if __name__ == "__main__":
    main()
