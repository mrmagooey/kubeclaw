/**
 * Bundle the one remaining entrypoint that sits on the install critical path.
 *
 * Node spends ~25s parsing and evaluating this project's ~7000-file module
 * graph on every pod start. Measured in-pod, same container, back to back:
 *
 *   import dist/index.js  (unbundled)   31.6s
 *   import a single esbuild bundle       6.5s
 *
 * It is CPU-bound, not I/O: repeated imports in a warm container are no faster.
 * The orchestrator gates the readiness of every `helm install`, and the e2e
 * suite performs ~51 of them, so this is the single largest lever on suite
 * runtime. (The channel host — and its own bundled entrypoint — left core for
 * kubeclaw-channel-template; the orchestrator-only figures above were never
 * isolated from the old two-entrypoint measurement, so they remain an
 * approximate baseline rather than a re-measured one.)
 *
 * dist/tool-server.js and dist/attachment-preprocessor.js are left alone:
 * they run in short-lived job pods that are not on the install path, and
 * bundling them would add build time and image size for no measured gain.
 *
 * EXTERNALS. better-sqlite3 is a native addon. sql.js is CommonJS and uses
 * __dirname at runtime to locate its .wasm file — bundling it produces
 * "ReferenceError: __dirname is not defined", and defining __dirname in a
 * banner does not help either, because it would resolve to the bundle's
 * directory (/app/dist) rather than node_modules/sql.js/dist where the wasm
 * actually lives. Both must stay external; they resolve from /app/node_modules
 * at runtime, which is where the entrypoints live.
 */
import { build } from 'esbuild';
import { rename, rm } from 'fs/promises';

const ENTRYPOINTS = ['index'];

for (const name of ENTRYPOINTS) {
  const infile = `dist/${name}.js`;
  const tmp = `dist/${name}.bundle.tmp.mjs`;
  // esbuild refuses to overwrite its own input, so build to a temp and swap.
  await build({
    entryPoints: [infile],
    outfile: tmp,
    bundle: true,
    platform: 'node',
    format: 'esm',
    target: 'node20',
    external: ['better-sqlite3', 'sql.js'],
    logLevel: 'error',
    // Bundled CommonJS deps expect `require`, which does not exist in ESM
    // output. Deliberately NOT declaring __dirname/__filename here: esbuild
    // already emits its own locals with those names, so a banner declaration
    // collides ("Identifier '__filename' has already been declared"). Any
    // package that genuinely needs __dirname to find its own data files must
    // be external instead — see sql.js above.
    banner: {
      js: [
        "import { createRequire as __cr } from 'module';",
        'const require = __cr(import.meta.url);',
      ].join('\n'),
    },
  });
  await rm(infile);
  await rename(tmp, infile);
  console.log(`bundled ${infile}`);
}
