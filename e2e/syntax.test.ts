/**
 * Every e2e test file must parse.
 *
 * A broken file does not fail loudly — vitest reports it as a single
 * file-level failure buried among hundreds of passing tests, and if the file
 * happens to sit in a phase nobody runs, it stays broken indefinitely. Three
 * files were broken this way by a scripted import insertion that landed inside
 * a multi-line `import { ... } from '...'` statement; it surfaced only when an
 * unrelated experiment happened to run one of them.
 *
 * esbuild parses ~150 files in well under a second, so this is cheap insurance.
 */
import { describe, it, expect } from 'vitest';
import { readdirSync } from 'fs';
import { join } from 'path';
import { transformSync } from 'esbuild';
import { readFileSync } from 'fs';

const E2E_DIR = join(process.cwd(), 'e2e');

describe('e2e sources parse', () => {
  it('every *.test.ts file is syntactically valid TypeScript', () => {
    const broken: string[] = [];
    for (const f of readdirSync(E2E_DIR).filter((n) => n.endsWith('.test.ts'))) {
      try {
        transformSync(readFileSync(join(E2E_DIR, f), 'utf8'), {
          loader: 'ts',
          sourcefile: f,
        });
      } catch (err) {
        broken.push(`${f}: ${(err as Error).message.split('\n')[0]}`);
      }
    }
    expect(broken, `Unparseable e2e files:\n${broken.join('\n')}`).toEqual([]);
  });

  it('helper imports are real top-level imports, not text inside a string', () => {
    // A scripted edit once inserted `import { kubeContext } from ...` directly
    // after `import sqlite3, sys, os` — a PYTHON import inside an embedded
    // heredoc. The file still parsed (it was just string content), grepping for
    // the import text matched it, and the failure only appeared at runtime as
    // "ReferenceError: kubeContext is not defined". Syntax checking cannot
    // catch that; position can.
    const offenders: string[] = [];
    const files = readdirSync(E2E_DIR)
      .filter((n) => n.endsWith('.test.ts'))
      // Exclude this file — it names kubeContext() in prose and in the regex
      // below, so it would flag itself.
      .filter((n) => n !== 'syntax.test.ts');
    for (const f of files) {
      const src = readFileSync(join(E2E_DIR, f), 'utf8');
      const lines = src.split('\n');
      const useIdx = lines.findIndex((l) => /\bkubeContext\(/.test(l));
      if (useIdx === -1) continue;
      // A real import sits at column 0; string content is always indented here.
      const impIdx = lines.findIndex((l) =>
        /^import \{[^}]*\bkubeContext\b[^}]*\} from '/.test(l),
      );
      if (impIdx === -1) offenders.push(`${f}: uses kubeContext() with no top-level import`);
      else if (impIdx > useIdx)
        offenders.push(`${f}: import at line ${impIdx + 1} is after first use at line ${useIdx + 1}`);
    }
    expect(offenders, offenders.join('\n')).toEqual([]);
  });
});
