//! OS integration that cannot avoid `unsafe` (OLE for the clipboard, the low-level keyboard hook).
//! The only crate in the workspace where `unsafe` is allowed; every block needs a `// SAFETY:`
//! comment. Filled in by plan 2, Tasks 8 and 9.
