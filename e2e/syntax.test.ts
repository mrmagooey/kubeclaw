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
});
