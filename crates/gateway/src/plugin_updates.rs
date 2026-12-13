//! Plugin catalog refresh and updates for this gateway's profile (`hermes_engine::plugins::updates`):
//! once when the gateway starts, then daily. The gateway runs while the desktop window is closed,
//! so updates land on schedule; the run time is kept in the profile, so a computer that slept
//! through the day catches up soon after it wakes.
use super::*;
use hermes_engine::{plugins::updates, settings::ProfileSettings};

/// How often the loop looks whether a run is due.
const POLL: Duration = Duration::from_secs(60 * 60);
/// The first run waits until startup work is done, spread so installs do not fetch together.
fn first_look() -> Duration {
    let spread = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos()) % 30;
    Duration::from_secs(20 + u64::from(spread))
}

/// Whether a build runs the update loop at all. The Quirky managed build never does, even when
/// the profile turns `plugin_auto_update` on. Callers pass `hermes_engine::managed::MANAGED`.
pub(super) fn allowed(managed: bool) -> bool {
    !managed
}

/// Whether a run may start under these settings.
fn enabled(managed: bool, settings: &ProfileSettings) -> bool {
    allowed(managed) && settings.plugin_auto_update
}

pub(super) fn start(shared: Arc<Shared>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut wait = first_look();
        // The first run after a start is not held to the daily schedule.
        let mut started = true;
        loop {
            tokio::select! {
                _ = shared.shutdown.cancelled() => break,
                _ = tokio::time::sleep(wait) => {}
            }
            wait = POLL;
            let root = shared.library.root().to_owned();
            if !ProfileSettings::load(&root).is_ok_and(|settings| enabled(hermes_engine::managed::MANAGED, &settings)) { continue; }
            if !std::mem::take(&mut started) && !updates::due(&updates::status(&root), chrono::Utc::now().timestamp()) { continue; }
            tokio::select! {
                _ = shared.shutdown.cancelled() => break,
                result = updates::run(&root) => match result {
                    Ok(status) => if let Some(line) = updates::summary(&status.outcomes) { eprintln!("plugin updates: {line}"); },
                    Err(error) => eprintln!("plugin updates: {error:#}"),
                },
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_update_follows_the_build_and_the_setting() {
        let mut settings = ProfileSettings { plugin_auto_update: true, ..ProfileSettings::default() };
        assert!(enabled(false, &settings));
        assert!(!enabled(true, &settings));
        assert!(allowed(false) && !allowed(true));
        settings.plugin_auto_update = false;
        assert!(!enabled(false, &settings) && !enabled(true, &settings));
    }
}
