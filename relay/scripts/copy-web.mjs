// Copies the hub's web client (crates/hub/web) into the relay's static assets at site/app/,
// so the Worker can serve the app itself when no hub is connected (see src/index.ts, "bundled app").
// The copy is gitignored; `npm run build`, predev, prepreview, predeploy and the tests run this.
// The hub's own tests (web/tests) are not part of the app and are left out.
import { cpSync, existsSync, mkdirSync, rmSync, readdirSync, statSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
export const SOURCE = path.resolve(here, "../../crates/hub/web");
export const TARGET = path.resolve(here, "../site/app");

export function copyWeb() {
  if (!existsSync(path.join(SOURCE, "index.html"))) throw new Error(`web client not found at ${SOURCE}`);
  rmSync(TARGET, { recursive: true, force: true });
  mkdirSync(TARGET, { recursive: true });
  cpSync(SOURCE, TARGET, { recursive: true, filter: (src) => path.basename(src) !== "tests" });
  let files = 0;
  const walk = (d) => {
    for (const f of readdirSync(d)) {
      const p = path.join(d, f);
      if (statSync(p).isDirectory()) walk(p);
      else files++;
    }
  };
  walk(TARGET);
  return files;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  console.log(`copy-web: ${copyWeb()} files -> site/app`);
}
