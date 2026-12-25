// Copies rrweb's built files from node_modules into the folders that ship
// them: the recorder into extension/vendor/rrweb (the extension loads it into
// the recorded page), the replayer and its styles into templates/vendor/rrweb
// (the report embeds them). The versions are pinned exactly in package.json;
// to update rrweb, change both pins, run `npm install`, then
// `npm run vendor:rrweb`, and review the diff. test/vendor.test.js fails while
// the copies differ from what this script writes.
//
// The files are copied as built, with a first line naming the package and its
// licence, and without their last line pointing at a source map that is not
// shipped. The licence files go along: rrweb's own (MIT; the npm packages
// carry none, so extension/vendor/rrweb/LICENSE is kept by hand, from the
// rrweb repository at the pinned tag), and the notices of the packages the
// builds bundle.

import { readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const EXTENSION = new URL('../', import.meta.url);
const NODE_MODULES = new URL('node_modules/', EXTENSION);
const EXTENSION_VENDOR = new URL('vendor/rrweb/', EXTENSION);
const TEMPLATES_VENDOR = new URL('../templates/vendor/rrweb/', EXTENSION);

/** Packages the builds include, by what bundles them. */
const BUNDLED = {
  record: ['base64-arraybuffer'],
  replay: ['@xstate/fsm', 'base64-arraybuffer', 'mitt', 'nanoid', 'picocolors', 'postcss'],
};

const read = (url) => readFileSync(url, 'utf8');
const packageJson = (name) => JSON.parse(read(new URL(`${name}/package.json`, NODE_MODULES)));

/** A built file without its source map comment, under a line naming its package. */
function built(name, file, comment) {
  const { version, license } = packageJson(name);
  const text = read(new URL(`${name}/dist/${file}`, NODE_MODULES))
    .replace(/\n?(\/\/# sourceMappingURL=\S+|\/\*# sourceMappingURL=\S+ \*\/)\s*$/, '')
    .trimEnd();
  return `${comment(`${name} ${version} | ${license} | https://github.com/rrweb-io/rrweb`)}\n${text}\n`;
}

/** The licence texts of the packages a build bundles. */
function notices(names) {
  const sections = names.map((name) => {
    const { version, license } = packageJson(name);
    const text = read(new URL(`${name}/LICENSE`, NODE_MODULES)).trim();
    return `${name} ${version} (${license})\n\n${text}`;
  });
  return `Packages bundled into the rrweb build in this folder, with their licences.\n\n${sections.join('\n\n---\n\n')}\n`;
}

const jsComment = (text) => `/*! ${text} */`;

/** Every file this script writes, as a URL and its contents. */
export function vendoredFiles() {
  const license = read(new URL('LICENSE', EXTENSION_VENDOR));
  return new Map([
    [new URL('record.min.js', EXTENSION_VENDOR), built('@rrweb/record', 'record.umd.min.cjs', jsComment)],
    [new URL('THIRD-PARTY-NOTICES', EXTENSION_VENDOR), notices(BUNDLED.record)],
    [new URL('replay.min.js', TEMPLATES_VENDOR), built('@rrweb/replay', 'replay.umd.min.cjs', jsComment)],
    [new URL('replay.min.css', TEMPLATES_VENDOR), built('@rrweb/replay', 'style.min.css', jsComment)],
    [new URL('LICENSE', TEMPLATES_VENDOR), license],
    [new URL('THIRD-PARTY-NOTICES', TEMPLATES_VENDOR), notices(BUNDLED.replay)],
  ]);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  for (const [url, contents] of vendoredFiles()) {
    writeFileSync(url, contents);
    console.log(`wrote ${fileURLToPath(url)}`);
  }
}
