//! What is known about the podcasts, and the lines of the Podcasts view.
use super::text::{self, clean};
use crate::podcast_sync::{Position, Preview, Why};
use crate::podcasts::Episode;

/// Audio converted in one second on an ordinary computer, for the guess at the time.
pub const CONVERTED_PER_SECOND: u64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Connecting,
    NotSignedIn,
    Failed,
    SignedIn,
}

/// Exists only if the config has an `[audiobookshelf]` section.
pub struct Pod {
    pub link: Link,
    pub problem: Option<String>,
    /// `None` until the server and the iPod have been compared.
    pub plan: Option<PodPlan>,
    /// First line shown, and how many fit.
    pub offset: usize,
    pub height: usize,
}

impl Default for Pod {
    fn default() -> Self {
        Pod {
            link: Link::Connecting,
            problem: None,
            plan: None,
            offset: 0,
            height: 0,
        }
    }
}

/// One line of the Podcasts view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PodLine {
    Heading(String),
    Blank,
    /// A podcast, and how much of it there is.
    Group(String, String),
    /// Something to the left and what is said about it to the right.
    Entry(String, String),
    Problem(String),
}

pub struct Group {
    pub podcast: String,
    pub episodes: usize,
    pub bytes: u64,
}

#[derive(Default)]
pub struct PodPlan {
    pub lines: Vec<PodLine>,
    /// Episodes to copy, by podcast.
    pub groups: Vec<Group>,
    /// Episodes to copy, damaged ones to copy again included.
    pub episodes: usize,
    /// Roughly what they will take on the iPod.
    pub bytes: u64,
    /// Playing time of those that have to be converted first.
    pub convert_ms: u64,
    pub to_server: usize,
    pub to_ipod: usize,
    /// Episodes leaving because they were finished, and for other reasons.
    pub finished: usize,
    pub other_removals: usize,
    pub unreadable: usize,
    /// Episodes that are not from Audiobookshelf (dbids).
    pub others: Vec<u64>,
}

impl PodPlan {
    pub fn removals(&self) -> usize {
        self.finished + self.other_removals
    }

    pub fn has_work(&self) -> bool {
        self.episodes + self.to_server + self.to_ipod + self.removals() > 0
    }

    pub fn new(preview: &Preview) -> Self {
        let mut plan = PodPlan {
            to_server: preview.to_server.len(),
            to_ipod: preview.to_ipod.len(),
            unreadable: preview.unreadable.len(),
            others: preview.others.iter().map(|o| o.dbid).collect(),
            ..PodPlan::default()
        };
        plan.positions(
            "Your place on the iPod, sent to Audiobookshelf",
            &preview.to_server,
        );
        plan.positions(
            "Your place from elsewhere, set on the iPod",
            &preview.to_ipod,
        );
        plan.copies(preview);
        if !preview.to_remove.is_empty() {
            plan.section(format!(
                "Leaving the iPod: {}",
                text::plural(preview.to_remove.len(), "episode")
            ));
        }
        for removal in &preview.to_remove {
            let why = match removal.why {
                Why::Deselected => "show deselected",
                Why::Finished => {
                    plan.finished += 1;
                    "finished"
                }
                Why::Gone => "gone from server",
                Why::Superseded => "newer ones are out",
                Why::Duplicate => "was there twice",
            };
            if removal.why != Why::Finished {
                plan.other_removals += 1;
            }
            plan.lines.push(PodLine::Entry(
                clean(&format!("{}: {}", removal.podcast, removal.title)),
                why.into(),
            ));
        }
        if !preview.others.is_empty() {
            plan.section(format!(
                "Not from Audiobookshelf: {}, {}",
                text::plural(preview.others.len(), "episode"),
                text::size(preview.others.iter().map(|o| o.size).sum())
            ));
        }
        for other in &preview.others {
            let name = if other.podcast.is_empty() {
                clean(&other.title)
            } else {
                clean(&format!("{}: {}", other.podcast, other.title))
            };
            plan.lines.push(PodLine::Entry(name, text::size(other.size)));
        }
        if !preview.unreadable.is_empty() {
            plan.section("Could not be read".into());
        }
        for (podcast, error) in &preview.unreadable {
            plan.lines
                .push(PodLine::Problem(clean(&format!("{podcast}: {error}"))));
        }
        plan
    }

    fn section(&mut self, heading: String) {
        if !self.lines.is_empty() {
            self.lines.push(PodLine::Blank);
        }
        self.lines.push(PodLine::Heading(heading));
    }

    fn positions(&mut self, heading: &str, positions: &[Position]) {
        if !positions.is_empty() {
            self.section(heading.into());
        }
        for p in positions {
            let at = if p.finished {
                "to the end".into()
            } else {
                let ms = u32::try_from(p.position_ms).unwrap_or(u32::MAX);
                format!("up to {}", text::length(ms))
            };
            self.lines.push(PodLine::Entry(
                clean(&format!("{}: {}", p.podcast, p.title)),
                at,
            ));
        }
    }

    fn copies(&mut self, preview: &Preview) {
        let added = preview.to_add.iter().map(|e| (e, false));
        let replaced = preview.to_replace.iter().map(|e| (e, true));
        // Podcasts in the order in which they first turn up.
        let mut groups: Vec<(String, Vec<(&Episode, bool)>)> = Vec::new();
        for (episode, damaged) in replaced.chain(added) {
            let podcast = clean(&episode.podcast);
            match groups.iter_mut().find(|g| g.0 == podcast) {
                Some(group) => group.1.push((episode, damaged)),
                None => groups.push((podcast, vec![(episode, damaged)])),
            }
            self.episodes += 1;
            self.bytes += size_on_ipod(episode);
            if converted(episode) {
                self.convert_ms += episode.duration_ms;
            }
        }
        if self.episodes == 0 {
            return;
        }
        self.section(format!(
            "To copy: {}, {}",
            text::plural(self.episodes, "episode"),
            text::size(self.bytes)
        ));
        for (podcast, episodes) in groups {
            let bytes = episodes.iter().map(|(e, _)| size_on_ipod(e)).sum();
            self.lines.push(PodLine::Group(
                podcast.clone(),
                format!(
                    "{}, {}",
                    text::plural(episodes.len(), "episode"),
                    text::size(bytes)
                ),
            ));
            for (episode, damaged) in &episodes {
                let mut title = clean(&episode.title);
                if *damaged {
                    title.push_str(" (damaged, copied again)");
                }
                let mut about = text::size(size_on_ipod(episode));
                if episode.duration_ms > 0 {
                    about = format!("{}  {about:>7}", text::playing(episode.duration_ms));
                }
                self.lines.push(PodLine::Entry(format!("  {title}"), about));
            }
            self.groups.push(Group {
                podcast,
                episodes: episodes.len(),
                bytes,
            });
        }
    }
}

/// MP3 and AAC are copied as they are; the rest is converted to AAC.
fn converted(episode: &Episode) -> bool {
    let codec = episode.file.as_ref().map_or("", |f| f.codec.as_str());
    !matches!(codec, "mp3" | "aac" | "")
}

/// As `podcast_sync` reckons it: AAC at 128 kbit/s is 16 bytes a millisecond.
fn size_on_ipod(episode: &Episode) -> u64 {
    if converted(episode) {
        episode.size.max(episode.duration_ms.saturating_mul(16))
    } else {
        episode.size
    }
}
