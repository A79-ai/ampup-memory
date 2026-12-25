// Node's permission model refuses fsync and fchmod outright, even on files it may write. The parser calls both as it
// saves its cache, and gives the save up when they fail: every run would then read every log again. A cache lost to a
// power cut is only worked out again, so here they do nothing. Imported before the parser.
import fs from "node:fs";
import { open } from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";

const file = await open(process.execPath, "r");
const handle = Object.getPrototypeOf(file);
await file.close();
for (const name of ["sync", "datasync", "chmod"]) handle[name] = async () => {};
fs.fsyncSync = fs.fdatasyncSync = fs.fchmodSync = () => {};
syncBuiltinESMExports();
