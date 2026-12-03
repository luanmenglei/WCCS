import { createHash } from "node:crypto";
import console from "node:console";
import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath, URL } from "node:url";

const root = fileURLToPath(new URL("../dist/", import.meta.url));
const name = "wccs-web-manifest.json";
const sha256 = (bytes) => createHash("sha256").update(bytes).digest("hex");
const files = [];

function collect(directory) {
    for (const entry of readdirSync(join(root, directory), {
        withFileTypes: true,
    })) {
        const path = directory ? directory + "/" + entry.name : entry.name;
        if (entry.isDirectory()) collect(path);
        else if (!entry.isFile())
            throw new Error("无效的 Web 构建文件 " + path);
        else if (path !== name) {
            files.push([path, sha256(readFileSync(join(root, path)))]);
        }
    }
}

collect("");
const html = readFileSync(join(root, "index.html"), "utf8");
const paths = new Set(files.map(([path]) => path));
for (const pattern of [
    /<script\b[^>]*\bsrc="\/([^"]+\.js)"/g,
    /<link\b[^>]*\brel="stylesheet"[^>]*\bhref="\/([^"]+\.css)"/g,
]) {
    const entries = [...html.matchAll(pattern)];
    if (!entries.length || entries.some(([, path]) => !paths.has(path))) {
        throw new Error("Web 构建缺少入口脚本或样式");
    }
}

files.sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
const manifest = JSON.stringify({ version: 1, files }) + "\n";
writeFileSync(join(root, name), manifest, { flag: "wx" });
console.log(name, sha256(manifest));
