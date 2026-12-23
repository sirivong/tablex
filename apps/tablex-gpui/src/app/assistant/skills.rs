//! The app's side of the user's skills: where they are (`<app data dir>/skills`), which are
//! offered in a chat, and the list the composer's `/` asks for. `engine_ai::skills` reads the
//! files, always off the UI thread; nothing watches them.

use super::*;
use engine_ai::skills::{self, Skill};
use std::collections::BTreeSet;
use std::path::PathBuf;

/// The folder of the skills under the app data directory.
pub(super) const FOLDER: &str = "skills";

/// What a chat's skills are read from: the folder, the names switched off in Settings and the
/// kind of the chat's connection.
#[derive(Debug, Clone, Default)]
pub struct SkillsSource {
    pub dir: Option<PathBuf>,
    pub off: Arc<BTreeSet<String>>,
    pub kind: Option<engine_agent::ConnectionKind>,
}

impl SkillsSource {
    /// The skills that are on and fit the connection. Reads files: not for the UI thread.
    pub fn offered(&self) -> Vec<Skill> {
        let Some(dir) = &self.dir else {
            return Vec::new();
        };
        let mut offered = skills::load(dir).skills;
        offered.retain(|skill| !self.off.contains(&skill.name) && skill.fits(self.kind));
        offered
    }
}

impl AppRoot {
    pub(super) fn assistant_skills_source(&self, connection: Option<&str>) -> SkillsSource {
        SkillsSource {
            dir: self.assistant.skills_dir.clone(),
            off: Arc::new(self.settings.ai.skills_off.clone()),
            kind: connection.and_then(|id| {
                let saved = self.saved_connections.iter().find(|saved| saved.matches_id(id))?;
                engine_agent::ConnectionKind::from_driver_id(saved.kind.driver_id())
            }),
        }
    }

    /// The composer's `/` list opened: reads the skills and hands them to it.
    pub(in crate::app) fn assistant_skills_list(&mut self, cx: &mut Context<Self>) {
        let Some(panel) = self.assistant.dock.panel.clone() else {
            return;
        };
        let scope = panel.read(cx).mention_scope(cx);
        let source =
            self.assistant_skills_source(scope.as_ref().map(|scope| scope.connection_id.as_str()));
        let read = cx.background_executor().spawn(async move { source.offered() });
        let panel = panel.downgrade();
        cx.spawn(async move |_, cx| {
            let offered = read.await;
            let _ = panel.update(cx, |panel, cx| panel.skill_source(offered, cx));
        })
        .detach();
    }
}
