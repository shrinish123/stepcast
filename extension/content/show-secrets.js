// Injected just before content/fields.js, in the same injection, for a
// recording made with redaction off (src/recorder.js). It tells that run of
// fields.js that nothing is secret: fields.js reads the flag at once and
// deletes it, so it never outlives this injection, and an injection without
// this script (a later recording with redaction on, in the same document)
// finds every rule back in force.
globalThis.__stepcastShowSecrets = true;
