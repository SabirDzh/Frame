import { build } from "esbuild-wasm";
import { createHash } from "node:crypto";
import { writeFileSync } from "node:fs";
const { outputFiles } = await build({entryPoints:["disk.js"], bundle:true, format:"esm",
  minify:true, charset:"ascii", write:false, platform:"browser", external:["node:crypto"], target:"es2022"});
const bytes=outputFiles[0].contents;
const hash=createHash("sha256").update(bytes).digest("hex");
if (hash !== "f52933c0c0facb5b7852008bc52ebbf72c4e45f0b86cbcece4b7c5c0eccf31e9") throw Error("Unexpected VOT bundle");
writeFileSync("frame-vot-3.3.1.mjs",bytes,{flag:"wx",mode:0o600});
