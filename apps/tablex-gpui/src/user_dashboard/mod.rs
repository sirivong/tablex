//! User dashboards, the parts that need no window: a grid of widgets, each a saved read query with a view.
//!
//! * `layout`: the 12 column grid (move, resize, collisions);
//! * `bind`: the filters written into a query as literals, per kind of connection;
//! * `schedule`: the bounded queue of runs, the cap on concurrent ones, stale answers, the refresh clock;
//! * `spec`: what a widget's view takes of its answer (the chart spec of the Chart of a result, a number, a table);
//! * `export`: the dashboard as one SVG (PNG is that SVG rasterised).
//!
//! The file format is `engine_connect::dashboard`; the tab, the editor and the runs are `app::user_dashboard`.

pub mod bind;
pub mod export;
pub mod layout;
pub mod schedule;
pub mod spec;
