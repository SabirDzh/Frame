// Build the optional, checksum-pinned Disk client outside the source tree.
// No lifecycle scripts, credentials or automatic Deno installation.
import { execFileSync } from "node:child_process";
import { copyFileSync, constants, mkdtempSync, lstatSync, realpathSync, rmSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { homedir, tmpdir } from "node:os";
const mac = process.platform === "darwin";
if (!mac && process.platform !== "win32") throw Error("Unsupported platform");
const base = join(mac ? join(homedir(),"Library/Application Support") : process.env.LOCALAPPDATA, "LocalVideoLibrary");
if (!lstatSync(base).isDirectory() || realpathSync(base) !== base) throw Error("Start Frame first");
const temp = mkdtempSync(join(tmpdir(),"frame-vot-"));
try {
  const options = {cwd:temp, stdio:"inherit"};
  for (const f of ["package.json","package-lock.json","build.mjs","disk.js"])
    copyFileSync(join(import.meta.dirname,"vot-bridge",f),join(temp,f));
  execFileSync(mac ? "npm" : "npm.cmd", ["ci","--no-audit","--ignore-scripts","--no-fund"], {...options,shell:!mac});
  execFileSync(process.execPath, ["build.mjs"], options);
  const name = "frame-vot-3.3.1.mjs";
  const dest = join(base,name);
  try {
    copyFileSync(join(temp,name),dest,constants.COPYFILE_EXCL);
  } catch (e) {
    if (e.code !== "EEXIST" || !lstatSync(dest).isFile() || !readFileSync(dest).equals(readFileSync(join(temp,name)))) throw e;
  }
  console.log("Frame VOT Disk helper verified");
} finally {
  rmSync(temp,{recursive:true,force:true});
}
