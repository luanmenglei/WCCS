"""Combine a verified client archive, public configuration and one explicit mother target."""
import argparse
import base64
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import ssl
from urllib.parse import urlsplit
import zipfile

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("client_package", ROOT / "scripts/package-client.py")
package = importlib.util.module_from_spec(spec)
spec.loader.exec_module(package)

MAX_CLIENT_BYTES = 1024 ** 3
MAX_CLIENT_ENTRIES = 16_384


def validate_public_ca(data, *, pem_only=False):
    """只允许一张 CA，拒绝解析器可能忽略的尾随内容。"""
    pem = re.fullmatch(rb"\s*-----BEGIN CERTIFICATE-----([A-Za-z0-9+/=\r\n]+)-----END CERTIFICATE-----\s*", data)
    if pem:
        der = base64.b64decode(b"".join(pem[1].split()), validate=True)
    elif pem_only:
        raise ValueError("请选择仅含一张公开 CA 证书的 PEM 文件")
    else:
        der = data
    trust = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    try:
        trust.load_verify_locations(cadata=der)
    except ssl.SSLError as error:
        raise ValueError("需要单张公开 CA 证书") from error
    if trust.get_ca_certs(binary_form=True) != [der]:
        raise ValueError("需要单张公开 CA 证书")


def read_public_ca(path, *, pem_only=False):
    with Path(path).open("rb") as stream:
        data = stream.read(1024 * 1024 + 1)
    if len(data) > 1024 * 1024:
        raise ValueError("CA 文件超过 1 MiB")
    validate_public_ca(data, pem_only=pem_only)
    return data


def read_verified_client(client):
    """验证内层包的文件清单，保留已发布的字节供镜像再次封装。"""
    with zipfile.ZipFile(client) as archive:
        entries = archive.infolist()
        if len(entries) > MAX_CLIENT_ENTRIES or sum(entry.file_size for entry in entries) > MAX_CLIENT_BYTES:
            raise ValueError("client archive exceeds unpacking limit")
        names = [entry.orig_filename for entry in entries]
        if names.count("manifest.json") != 1:
            raise ValueError("expected one client manifest")
        package.validate_archive_paths(name for name in names if name != "manifest.json")
        manifest_size = archive.getinfo("manifest.json").file_size
        if manifest_size > 8 * 1024 * 1024:
            raise ValueError("client manifest too large")
        with archive.open("manifest.json") as member:
            files = {"manifest.json": member.read(manifest_size + 1)}
        manifest = json.loads(files["manifest.json"])
        if manifest.get("schema_version") != 1 or manifest.get("state_schema") != 1 or manifest.get("target") != "x86_64-pc-windows-msvc":
            raise ValueError("unsupported client package")
        required_files = {
            "bin/wccs-agent.exe", "bin/wccs-session.exe", "bin/wccs-inventory.exe",
            "bin/wccs-login-provider.dll", "runtime/pwsh.exe",
        } | {"scripts/" + name for name in package.SCRIPTS}
        expected = {item["path"] for item in manifest["files"]}
        if not required_files.issubset(expected):
            raise ValueError("incomplete client package")
        if set(names) - {"manifest.json"} != expected or len(manifest["files"]) + 1 != len(names):
            raise ValueError("unlisted client material")
        for item in manifest["files"]:
            name = item["path"]
            if archive.getinfo(name).file_size != item["size"]:
                raise ValueError("client size mismatch")
            with archive.open(name) as member:
                data = member.read(item["size"] + 1)
            if len(data) != item["size"] or package.digest(data) != item["sha256"]:
                raise ValueError("client checksum mismatch")
            files[name] = data
    private_pem = re.compile(rb"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----[ \t]*\r?\n(?:[A-Za-z0-9+/=]{16,}|Proc-Type:)")
    if any(Path(name).suffix.lower() in {".key", ".pem", ".p12", ".pfx"} or private_pem.search(data)
           for name, data in files.items()):
        raise ValueError("基础客户端包中含疑似私钥材料，请重新构建")
    return manifest["version"], files


def image_configuration(target, certificate, version):
    """母机绑定信息只进入现场目标文件，随镜像分发的配置只含公共字段。"""
    required = {"machine_name", "machine_guid", "install_directory", "service_name", "server", "ca_sha256"}
    if set(target) != required:
        raise ValueError("mother target must contain only public target fields")
    server = target["server"]
    if server is not None and not isinstance(server, str):
        raise ValueError("invalid mother server")
    if server and server.strip():
        url = urlsplit(server)
        if (not re.fullmatch(r"https://[^/?#@\\\s]+/?", server, re.I) or not url.hostname
                or any(ord(c) < 32 for c in server) or url.port == 0):
            raise ValueError("mother server must be a credential-free HTTPS origin")
    if package.digest(certificate).lower() != target["ca_sha256"].lower():
        raise ValueError("CA checksum mismatch")
    configuration = {key: target[key] for key in ("server", "ca_sha256", "install_directory", "service_name")}
    configuration.update(schema_version=1, image_version=version)
    return configuration


def build(client, ca, target, output):
    version, files = read_verified_client(client)
    certificate = read_public_ca(ca)
    configuration = image_configuration(target, certificate, version)
    payload = {"image/package/" + name: data for name, data in files.items()}
    payload["image/image.json"] = (json.dumps(configuration, indent=2) + "\n").encode()
    payload["image/ca.crt"] = certificate
    payload["mother-target.json"] = (json.dumps(target, indent=2) + "\n").encode()
    payload["image-mother.ps1"] = (ROOT / "scripts/image-mother.ps1").read_bytes()
    payload["READ-ME.md"] = (ROOT / "docs/tasks/image-deployment-field-guide.md").read_bytes()
    payload["M3-M5-FIELD-GUIDE.md"] = (ROOT / "docs/tasks/m3-m5-field-guide.md").read_bytes()
    contest_spec = importlib.util.spec_from_file_location("contest_package", ROOT / "scripts/package-contest-scripts.py")
    contest_package = importlib.util.module_from_spec(contest_spec)
    contest_spec.loader.exec_module(contest_package)
    contest_manifest = contest_package.build(ROOT / "scripts/contest", "wccs-contest", "v2", "v1",
                                             "powershell", "7.6.9.500", "WCCS", "Project-internal")
    payload["contest-scripts-v2.json"] = (json.dumps(contest_manifest, ensure_ascii=False, indent=2) + "\n").encode()
    for filename, action in (("01-upgrade-mother", "Upgrade"), ("02-seal-mother", "Seal"), ("03-diagnose", "Diagnose"), ("04-recover-teaching", "Recover")):
        payload[filename + ".cmd"] = (
            '@echo off\r\n"%~dp0image\\package\\runtime\\pwsh.exe" -NoProfile -ExecutionPolicy Bypass '
            f'-File "%~dp0image-mother.ps1" -Action {action}\r\n'
            'if errorlevel 1 pause\r\nexit /b %errorlevel%\r\n'
        ).encode()
    package.write_archive(Path(output), payload, {"schema_version": 1, "version": version, "purpose": "image-preparation"})
    checksum = hashlib.sha256(Path(output).read_bytes()).hexdigest()
    Path(str(output) + ".sha256").write_text(checksum + "  " + Path(output).name + "\n", encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--client", type=Path, required=True)
    parser.add_argument("--ca", type=Path, required=True)
    parser.add_argument("--mother-target", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    build(args.client, args.ca, json.loads(args.mother_target.read_text(encoding="utf-8-sig")), args.output)


if __name__ == "__main__":
    main()
