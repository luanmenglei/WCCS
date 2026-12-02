"""WCCS site certificates, offline client packaging and on-demand discovery."""
import argparse
from contextlib import contextmanager
import hashlib
import importlib.util
import ipaddress
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import time

HOST = "wccs-site.invalid"
PORT = 48731
BEACON = b"WCCS-DISCOVER/1"
ROOT = Path(__file__).resolve().parents[1]


def output_path(value):
    path = Path(value).resolve()
    if path.is_relative_to(ROOT) and not any(path.is_relative_to(ROOT / d) for d in ("secrets", "local", "artifacts")):
        raise ValueError("仓库内的部署材料请放在 secrets、local 或 artifacts 中")
    return path


@contextmanager
def private_directory(value):
    path = output_path(value)
    path.mkdir(parents=True, mode=0o700, exist_ok=False)
    try:
        if os.name == "nt":
            user = subprocess.check_output(["whoami", "/user", "/fo", "csv", "/nh"])
            sid = re.search(rb"S-1-[0-9-]+", user).group().decode()
            subprocess.run(["icacls", str(path), "/inheritance:r", "/grant:r",
                            f"*{sid}:(OI)(CI)F", "*S-1-5-18:(OI)(CI)F"],
                           check=True, stdout=subprocess.DEVNULL)
        yield path
    except BaseException:
        # This command created the directory exclusively.
        shutil.rmtree(path)
        raise


def openssl(*args):
    exe = shutil.which("openssl")
    if not exe and os.name == "nt":
        exe = Path(os.environ["ProgramFiles"]) / "Git/usr/bin/openssl.exe"
    if not exe or not Path(exe).is_file():
        raise ValueError("签发证书需要 OpenSSL 3，Windows 也支持 Git for Windows 的 OpenSSL")
    env = os.environ.copy()
    config = Path(exe).resolve().parent.parent / "ssl/openssl.cnf"
    if config.is_file() and not Path(env.get("OPENSSL_CONF") or "").is_file():
        env["OPENSSL_CONF"] = str(config)
    subprocess.run([exe, *args], check=True, env=env)


def init_ca(args):
    with private_directory(args.output) as out:
        openssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-noenc",
                "-sha256", "-days", "3650", "-subj", "/CN=WCCS Site CA",
                "-addext", "basicConstraints=critical,CA:TRUE,pathlen:0",
                "-addext", "keyUsage=critical,keyCertSign,cRLSign",
                "-keyout", out / "ca.key", "-out", out / "ca.crt")
    print("赛场 CA 已生成。客户端打包只使用 ca.crt。")


def issue_server(args):
    authority = Path(args.authority).resolve(strict=True)
    sans = ["DNS:" + HOST]
    for name in args.admin_name:
        try:
            sans.append("IP:" + str(ipaddress.ip_address(name)))
        except ValueError:
            if len(name) > 253 or not all(re.fullmatch(r"[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?", s)
                                          for s in name.split(".")):
                raise ValueError("管理入口名称无效") from None
            sans.append("DNS:" + name)
    with private_directory(args.output) as out, tempfile.TemporaryDirectory() as tmp:
        csr, ext = Path(tmp) / "server.csr", Path(tmp) / "leaf.cnf"
        ext.write_text("basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\n"
                       "extendedKeyUsage=serverAuth\nsubjectAltName=" + ",".join(sans) + "\n", encoding="ascii")
        openssl("req", "-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-noenc",
                "-subj", "/CN=" + HOST, "-keyout", out / "server.key", "-out", csr)
        openssl("x509", "-req", "-in", csr, "-CA", authority / "ca.crt", "-CAkey", authority / "ca.key",
                "-set_serial", hex(secrets.randbits(128) or 1), "-days", "365", "-sha256",
                "-extfile", ext, "-out", out / "server.crt")
        openssl("verify", "-purpose", "sslserver", "-verify_hostname", HOST, "-CAfile",
                authority / "ca.crt", out / "server.crt")
    print("部署 server.crt 和 server.key。")


def bundle(args):
    spec = importlib.util.spec_from_file_location("image_package", ROOT / "scripts/package-image.py")
    image = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(image)
    ca = Path(args.ca).read_bytes()
    if not re.fullmatch(rb"\s*-----BEGIN CERTIFICATE-----[A-Za-z0-9+/=\r\n]+-----END CERTIFICATE-----\s*", ca):
        raise ValueError("请选择仅含一张公开 CA 证书的 PEM 文件")
    trust = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    trust.load_verify_locations(cadata=ca.decode("ascii"))
    if trust.cert_store_stats()["x509_ca"] != 1:
        raise ValueError("需要 CA 证书")
    version, files = image.read_verified_client(args.client)
    private_pem = re.compile(rb"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----\r?\n[A-Za-z0-9+/=]{16,}")
    for name, data in files.items():
        if Path(name).suffix.lower() in {".key", ".pem", ".p12", ".pfx"} or private_pem.search(data):
            raise ValueError("基础客户端包中含疑似私钥材料，请重新构建")
    if b"device.site-ca.der" not in files["scripts/client-field.ps1"]:
        raise ValueError("请用支持赛场发现的源码重新构建客户端")
    cfg = dict(schema_version=1, image_version=version, server="https://" + HOST,
               ca_sha256=hashlib.sha256(ca).hexdigest(), install_directory=r"C:\Program Files\WCCS",
               service_name="WCCS-Agent")
    payload = {"image/package/" + k: v for k, v in files.items()}
    payload.update({"image/image.json": json.dumps(cfg, indent=2).encode(), "image/ca.crt": ca,
                    "image-deployment-field-guide.md": (ROOT / "docs/tasks/image-deployment-field-guide.md").read_bytes(),
                    "server-cutover.md": (ROOT / "docs/tasks/server-cutover.md").read_bytes(),
                    "install-site.ps1": (ROOT / "scripts/install-site.ps1").read_bytes(),
                    "README.md": (ROOT / "docs/tasks/site-discovery.md").read_bytes(),
                    "install.cmd": b'@echo off\r\n"%~dp0image\\package\\runtime\\pwsh.exe" -NoProfile -ExecutionPolicy Bypass -File "%~dp0install-site.ps1" %*\r\nexit /b %errorlevel%\r\n'})
    output = output_path(args.output)
    output.parent.mkdir(parents=True, exist_ok=True)
    image.package.write_archive(output, payload, {"schema_version": 1, "version": version, "purpose": "site-client"})
    with output.open("rb") as archive:
        digest = hashlib.file_digest(archive, "sha256").hexdigest()
    print("SHA-256", digest)
    print("客户端包已生成", output)


def announce(args):
    network = ipaddress.IPv4Network(args.network, strict=False)
    if network.prefixlen < 16 or network.network_address.packed[0] == 0 or network.broadcast_address.packed[0] >= 224:
        raise ValueError("请选择机房单播 IPv4 网段，每次最多 /16")
    if not 1 <= args.rounds <= 120 or not 1 <= args.interval <= 3600:
        raise ValueError("轮数须在 1～120，间隔须在 1～3600 秒")
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sender:
        if args.source:
            sender.bind((str(ipaddress.IPv4Address(args.source)), 0))
        for turn in range(args.rounds):
            count = 0
            for address in network.hosts():
                sender.sendto(BEACON, (str(address), PORT))
                count += 1
                time.sleep(0.005)
            print(f"第 {turn + 1} 轮已发送 {count} 个通知。上线及申请结果见管理台。", flush=True)
            if turn + 1 < args.rounds:
                time.sleep(args.interval)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    ca = sub.add_parser("init-ca", help="新建离线赛场 CA")
    ca.add_argument("--output", required=True)
    leaf = sub.add_parser("issue-server", help="签发或续签服务器证书")
    leaf.add_argument("--authority", required=True)
    leaf.add_argument("--output", required=True)
    leaf.add_argument("--admin-name", action="append", default=[], help="额外的管理浏览器域名或 IP")
    client = sub.add_parser("bundle-client", help="打包免填 IP 的 Windows 客户端")
    for name in ("client", "ca", "output"):
        client.add_argument("--" + name, required=True)
    discover = sub.add_parser("announce", help="从服务器向指定机房发送发现通知")
    discover.add_argument("--network", required=True)
    discover.add_argument("--source")
    discover.add_argument("--rounds", type=int, default=1)
    discover.add_argument("--interval", type=int, default=30)
    args = parser.parse_args()
    {"init-ca": init_ca, "issue-server": issue_server, "bundle-client": bundle, "announce": announce}[args.action](args)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
