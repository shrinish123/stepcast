// Fuller previews of the objects a page logs while the debugger is
// attached. Chrome sends each console call (Runtime.consoleAPICalled) with a
// preview of every object argument, which holds its first five properties
// and says it overflows when it has more. DevTools shows the rest when the
// object is expanded, by asking for it (Runtime.getProperties); a report has
// no page to ask later, so the recorder asks at once, for the first
// MAX_EXPANDED objects of a call whose previews overflow, and sends the call
// with the properties it got (MAX_PROPERTIES at most, each with the preview
// of its own value, as DevTools shows one level down).
//
// Only plain objects are asked for: an array's preview already holds its
// first hundred items, and the entries of a Map or a Set, or the parts of an
// error or a node, are not own properties. Runtime.getProperties never runs
// the page's code: an accessor comes back as its getter and setter, shown as
// `(...)`, as DevTools shows it until clicked.
//
// What it costs: one debugger call per object (MAX_EXPANDED per call), each
// given EXPAND_TIMEOUT_MS; Chrome lists all of the object's own properties
// in its answer, so a huge dictionary costs in proportion, which is why
// MAX_EXPANDING of these calls are under way at once at most: a page
// logging in a loop gets its later objects as Chrome previewed them.

/** Objects of one console call whose properties are asked for, at most. */
export const MAX_EXPANDED = 3;
/** Properties a fuller preview holds, at most, as page-console.js reads them. */
export const MAX_PROPERTIES = 100;
/** Characters of one property's value kept, at most. */
export const MAX_VALUE_TEXT = 4000;
/** How long one Runtime.getProperties may take. */
export const EXPAND_TIMEOUT_MS = 500;
/** Runtime.getProperties calls under way at once, per recording, at most. */
export const MAX_EXPANDING = 8;
/** Levels of properties a logged object keeps, its own first: `a.b.c.d`. */
export const MAX_DEPTH = 4;
/** Runtime.getProperties calls for one console call, at most. */
export const MAX_CALLS = 24;
/** Properties kept of an object below the one logged. */
export const MAX_NESTED_PROPERTIES = 50;
/** How long all the asking for one console call may take. */
export const EXPAND_TOTAL_MS = 1500;

/** A plain object or an array, whose own properties are what it holds. */
const isContainer = (value) => value?.type === 'object' && (value.subtype === undefined || value.subtype === 'array') && typeof value.objectId === 'string';

/**
 * Whether Chrome's preview leaves something out: it overflows, or a
 * property holds an object or array it shows only by name (`nested: Object`).
 */
export function previewIsShort(preview) {
  if (!preview || typeof preview !== 'object') return true;
  if (preview.overflow === true) return true;
  const properties = Array.isArray(preview.properties) ? preview.properties : [];
  return properties.some((p) => p?.type === 'object' && p.subtype !== 'null' && !p.valuePreview);
}

/**
 * The indices of the arguments of a Runtime.consoleAPICalled worth asking
 * the debugger for (plain objects and arrays whose preview leaves something
 * out), MAX_EXPANDED at most.
 */
export function expandable(params) {
  const args = Array.isArray(params?.args) ? params.args : [];
  const found = [];
  for (let i = 0; i < args.length && found.length < MAX_EXPANDED; i += 1) {
    const arg = args[i];
    if (isContainer(arg) && previewIsShort(arg.preview)) found.push(i);
  }
  return found;
}

/**
 * Fills in the previews of `args` at `indices` from the debugger, a level
 * at a time, down to MAX_DEPTH: each level's objects are asked for at once
 * (`ask(objectId)` is Runtime.getProperties's answer, or null when it
 * failed), as far as `budget.calls` allows. What it has read is in `args`
 * as it goes, so a caller that stops waiting keeps it; set `budget.stopped`
 * then, and nothing changes after.
 */
export async function expandInto(ask, args, indices, budget) {
  let level = indices.map((index) => ({
    objectId: args[index].objectId,
    base: args[index].preview,
    set: (preview) => {
      args[index] = { ...args[index], preview };
    },
  }));
  for (let depth = 1; depth <= MAX_DEPTH && level.length > 0 && !budget.stopped; depth += 1) {
    const asked = level.slice(0, Math.max(0, budget.calls));
    budget.calls -= asked.length;
    const results = await Promise.all(asked.map((item) => ask(item.objectId)));
    if (budget.stopped) return;
    const limit = depth === 1 ? MAX_PROPERTIES : MAX_NESTED_PROPERTIES;
    const next = [];
    asked.forEach((item, k) => {
      const descriptors = Array.isArray(results[k]?.result) ? results[k].result : null;
      if (!descriptors) return;
      const properties = [];
      let overflow = false;
      for (const descriptor of descriptors) {
        const property = propertyPreview(descriptor);
        if (property === null) continue;
        if (properties.length === limit) {
          overflow = true;
          break;
        }
        const { value } = descriptor;
        if (depth < MAX_DEPTH && isContainer(value)) {
          const base = value.preview && typeof value.preview === 'object'
            ? value.preview
            : { type: 'object', ...(value.subtype ? { subtype: value.subtype } : {}), description: property.value, overflow: false, properties: [] };
          next.push({ objectId: value.objectId, base, set: (preview) => { property.valuePreview = preview; } });
        }
        properties.push(property);
      }
      item.set({ ...(item.base ?? { type: 'object' }), overflow, properties });
    });
    level = next;
  }
}

const clip = (text) => (text.length > MAX_VALUE_TEXT ? text.slice(0, MAX_VALUE_TEXT) : text);

/** The text a preview shows for a property's Runtime.RemoteObject value. */
function valueText(value) {
  if (typeof value.description === 'string') return clip(value.description);
  if (typeof value.unserializableValue === 'string') return clip(value.unserializableValue);
  try {
    return clip(String(value.value));
  } catch {
    return '';
  }
}

/**
 * One Runtime.PropertyDescriptor as a Runtime.PropertyPreview, or null when
 * a preview leaves it out (not enumerable, not own, a symbol).
 */
export function propertyPreview(descriptor) {
  if (!descriptor || typeof descriptor.name !== 'string' || descriptor.enumerable !== true || descriptor.isOwn === false) return null;
  if (descriptor.symbol) return null;
  const { value } = descriptor;
  if (!value || typeof value !== 'object') {
    return descriptor.get || descriptor.set ? { name: descriptor.name, type: 'accessor', value: '(...)' } : null;
  }
  const preview = { name: descriptor.name, type: typeof value.type === 'string' ? value.type : 'undefined' };
  if (typeof value.subtype === 'string') preview.subtype = value.subtype;
  preview.value = valueText(value);
  if (value.preview && typeof value.preview === 'object') preview.valuePreview = value.preview;
  return preview;
}

/**
 * The preview of an object from Runtime.getProperties's answer `result`
 * (`{result: PropertyDescriptor[]}`), in place of Chrome's first five, or
 * null when the answer holds none.
 */
export function fullerPreview(preview, result) {
  const descriptors = Array.isArray(result?.result) ? result.result : null;
  if (!descriptors) return null;
  const properties = [];
  let overflow = false;
  for (const descriptor of descriptors) {
    const property = propertyPreview(descriptor);
    if (property === null) continue;
    if (properties.length === MAX_PROPERTIES) {
      overflow = true;
      break;
    }
    properties.push(property);
  }
  if (properties.length === 0) return null;
  return { ...preview, overflow, properties };
}

/**
 * `params` of a Runtime.consoleAPICalled with the previews of the arguments
 * at `indices` made fuller from `results` (each a Runtime.getProperties
 * answer, or null when it failed). Chrome's object is not changed.
 */
export function withFullerPreviews(params, indices, results) {
  const args = [...params.args];
  indices.forEach((index, i) => {
    const preview = results[i] ? fullerPreview(args[index].preview, results[i]) : null;
    if (preview) args[index] = { ...args[index], preview };
  });
  return { ...params, args };
}
