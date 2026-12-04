//! Render pipeline: RenderSpec → terminal Lines, scrollback entry → Lines.
//!
//! - `render_spec` — Pure functions: `RenderSpec` tree → styled `Line`s, markdown parser, visual
//!   layout engine. No knowledge of Message/ScrollbackEntry.
//! - `scrollback` — Message-aware: `ScrollbackEntry` → `Line`s with role-aware
//!   header/body/separator rendering. Delegates to `render_spec` for rich content.

pub(crate) mod render_spec;
pub(crate) mod scrollback;

pub(crate) use render_spec::{
    RenderKeyValue, RenderSpec, RenderTone, layout_visual_text, visual_lines,
};
pub(crate) use scrollback::scrollback_entry_to_lines;
