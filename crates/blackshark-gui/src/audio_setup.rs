//! Offers to set up the headset's separate Game and Chat outputs.
//!
//! The dongle has two outputs, but PipeWire only shows both when told to use its
//! `usb-gaming-headset` profile set. A udev rule does that. Nothing is changed until the
//! user asks for it, and only that one file is ever written or removed.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use tokio::process::Command;

pub const RULE_PATH: &str = "/etc/udev/rules.d/91-blackshark-audio.rules";
pub const RULE: &str = include_str!("../../../pkg/91-blackshark-audio.rules");

const RULE_DIRS: [&str; 5] = [
    "/etc/udev/rules.d",
    "/run/udev/rules.d",
    "/usr/local/lib/udev/rules.d",
    "/usr/lib/udev/rules.d",
    "/lib/udev/rules.d",
];
const PROFILE_SET: &str = "/usr/share/alsa-card-profile/mixer/profile-sets/usb-gaming-headset.conf";

const VENDOR_ID: &str = "0x1532";
const PRODUCT_ID: &str = "0x0577";

/// Run as root with $1 = rule, $2 = path. `set -C` refuses to overwrite an existing file.
const INSTALL: &str = r#"set -eC
umask 022
mkdir -p "${2%/*}"
printf %s "$1" > "$2"
udevadm control --reload"#;

/// Run as root with $1 = rule, $2 = path. Only removes the file if it is still ours.
const REMOVE: &str = r#"set -e
if [ -L "$2" ] || [ "$(cat "$2"; echo x)" != "$1x" ]; then
    echo "$2 was changed, leaving it alone" >&2
    exit 1
fi
rm "$2"
udevadm control --reload"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setup {
    /// Nothing to offer; the reason is for the log.
    None(&'static str),
    /// The outputs are missing and our rule would bring them up.
    Offer,
    /// Our rule is installed. `replug`: the dongle has not picked it up yet.
    Installed { replug: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outputs {
    pub setup: Setup,
    /// The headset's own Game and Chat outputs are both in use right now.
    pub active: bool,
}

/// The dongle's sound card as PipeWire sees it.
#[derive(Debug, Default)]
struct Card {
    /// Set by a udev or WirePlumber rule; absent on an untouched system.
    profile_set: Option<String>,
    active_profile: String,
    has_game_output: bool,
}

impl Card {
    fn outputs_active(&self) -> bool {
        self.active_profile.contains("stereo-game") && self.active_profile.contains("-chat")
    }
}

pub async fn detect() -> Outputs {
    let rule = std::fs::read_to_string(RULE_PATH).ok();
    let exists = Path::new(RULE_PATH).symlink_metadata().is_ok();
    let card = find_card().await;
    let setup = decide(
        exists.then(|| rule.as_deref() == Some(RULE)),
        other_rule(&RULE_DIRS.map(PathBuf::from)),
        Path::new(PROFILE_SET).exists(),
        card.as_ref(),
    );
    Outputs {
        setup,
        active: card.is_some_and(|c| c.outputs_active()),
    }
}

/// `our_file`: whether the file at `RULE_PATH` is unchanged, `None` if there is none.
fn decide(
    our_file: Option<bool>,
    other_rule: bool,
    profile_set_exists: bool,
    card: Option<&Card>,
) -> Setup {
    match our_file {
        Some(true) => {
            return Setup::Installed {
                replug: card.is_some_and(|c| !c.has_game_output),
            }
        }
        Some(false) => return Setup::None("our rule file was changed, leaving it alone"),
        None => {}
    }
    let Some(card) = card else {
        return Setup::None("no dongle with a sound card found");
    };
    if card.has_game_output {
        Setup::None("both outputs are already available")
    } else if other_rule {
        Setup::None("another udev rule already sets this up (replug the dongle to apply it)")
    } else if card.profile_set.is_some() {
        Setup::None("the dongle already has a custom audio profile set")
    } else if ["pro-audio", "off"].contains(&card.active_profile.as_str()) {
        Setup::None("the sound card is set to Pro Audio or Off")
    } else if !profile_set_exists {
        Setup::None("PipeWire's usb-gaming-headset profile set is not installed")
    } else {
        Setup::Offer
    }
}

/// Whether a udev rule other than ours picks a profile set for the dongle.
fn other_rule(dirs: &[PathBuf]) -> bool {
    dirs.iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "rules"))
        .filter(|path| path != Path::new(RULE_PATH))
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .any(|text| {
            text.replace("\\\n", " ").lines().any(|line| {
                !line.trim_start().starts_with('#')
                    && line.contains("ACP_PROFILE_SET")
                    && line.contains("0577")
            })
        })
}

async fn find_card() -> Option<Card> {
    let output = Command::new("pactl")
        .args(["--format=json", "list", "cards"])
        .output()
        .await
        .ok()?;
    parse_card(&serde_json::from_slice(&output.stdout).ok()?)
}

fn parse_card(cards: &serde_json::Value) -> Option<Card> {
    let card = cards.as_array()?.iter().find(|c| {
        c["properties"]["device.vendor.id"] == VENDOR_ID
            && c["properties"]["device.product.id"] == PRODUCT_ID
    })?;
    Some(Card {
        profile_set: card["properties"]["device.profile-set"]
            .as_str()
            .map(str::to_owned),
        active_profile: card["active_profile"].as_str().unwrap_or("").to_owned(),
        has_game_output: card["profiles"]
            .as_object()?
            .keys()
            .any(|name| name.contains("stereo-game")),
    })
}

/// Install the rule. Asks for the administrator password.
pub async fn install() -> Result<()> {
    run("pkexec", INSTALL, RULE_PATH).await?;
    eprintln!("blackshark-gui: installed {RULE_PATH}");
    Ok(())
}

/// Remove the rule again. Asks for the administrator password.
pub async fn remove() -> Result<()> {
    run("pkexec", REMOVE, RULE_PATH).await?;
    eprintln!("blackshark-gui: removed {RULE_PATH}");
    Ok(())
}

/// Run one of the scripts above; `launcher` is what gives it root.
async fn run(launcher: &str, script: &str, path: &str) -> Result<()> {
    let output = Command::new(launcher)
        .args(["/bin/sh", "-c", script, "sh", RULE, path])
        .output()
        .await
        .with_context(|| format!("{launcher} not found"))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    match output.status.code() {
        Some(0) => Ok(()),
        Some(126) => bail!("cancelled, nothing was changed"),
        Some(127) => bail!("not authorised: {}", stderr.trim()),
        _ => bail!("{}", stderr.trim()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    const USER_RULE: &str = r#"SUBSYSTEM=="sound", ATTRS{idVendor}=="1532", ATTRS{idProduct}=="0577", ENV{ACP_PROFILE_SET}="usb-gaming-headset.conf""#;

    /// An empty directory, removed again at the end of the test.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("blackshark-{}-{n}", std::process::id()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn rule(&self) -> PathBuf {
            self.0.join("rules.d/91-blackshark-audio.rules")
        }

        /// Run a script here, without root and with a stand-in for udevadm.
        async fn run(&self, script: &str) -> Result<()> {
            let script = format!("udevadm() {{ :; }}\n{script}");
            run("env", &script, self.rule().to_str().unwrap()).await
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `pactl --format=json list cards` with a dongle that has these profiles.
    fn card(profiles: &[&str], active: &str, profile_set: Option<&str>) -> Option<Card> {
        let mut json = serde_json::json!([
            {"properties": {"device.vendor.id": "0x1022"}, "profiles": {}, "active_profile": null},
            {
                "properties": {"device.vendor.id": "0x1532", "device.product.id": "0x0577"},
                "profiles": {},
                "active_profile": active,
            },
        ]);
        for p in profiles {
            json[1]["profiles"][p] = serde_json::json!({});
        }
        if let Some(set) = profile_set {
            json[1]["properties"]["device.profile-set"] = set.into();
        }
        parse_card(&json)
    }

    fn plain() -> Option<Card> {
        let active = "output:analog-stereo+input:mono-fallback";
        card(&["off", active, "pro-audio"], active, None)
    }

    fn both() -> Option<Card> {
        let active = "output:stereo-game+output:stereo-chat+input:mono-chat";
        card(&["off", active], active, Some("usb-gaming-headset.conf"))
    }

    #[test]
    fn offered_only_when_the_outputs_are_missing() {
        assert_eq!(decide(None, false, true, plain().as_ref()), Setup::Offer);
        for (other_rule, profile_set_exists, card) in [
            (false, true, None),
            (false, true, both()),
            (true, true, plain()),
            (false, false, plain()),
            (false, true, card(&["a"], "a", Some("custom.conf"))),
            (false, true, card(&["pro-audio"], "pro-audio", None)),
            (false, true, card(&["off"], "off", None)),
        ] {
            let setup = decide(None, other_rule, profile_set_exists, card.as_ref());
            assert!(matches!(setup, Setup::None(_)), "{setup:?}");
        }
    }

    #[test]
    fn outputs_are_active_only_while_their_profile_is_selected() {
        assert!(both().unwrap().outputs_active());
        assert!(!plain().unwrap().outputs_active());
        let available = card(&["output:stereo-game+output:stereo-chat"], "off", None);
        assert!(!available.unwrap().outputs_active());
    }

    #[test]
    fn undo_is_available_while_our_rule_is_unchanged() {
        let installed = |replug| Setup::Installed { replug };
        assert_eq!(
            decide(Some(true), false, true, plain().as_ref()),
            installed(true)
        );
        assert_eq!(
            decide(Some(true), false, true, both().as_ref()),
            installed(false)
        );
        assert_eq!(decide(Some(true), false, true, None), installed(false));
        assert!(matches!(
            decide(Some(false), false, true, plain().as_ref()),
            Setup::None(_)
        ));
    }

    #[test]
    fn existing_rules_are_recognised() {
        let dir = TempDir::new();
        let dirs = [dir.0.join("missing"), dir.0.clone()];
        let file = dir.0.join("99-mine.rules");
        assert!(!other_rule(&dirs));
        for (text, expected) in [
            (USER_RULE.to_owned(), true),
            (USER_RULE.replace(", ENV", ", \\\n  ENV"), true),
            (USER_RULE.replace("0577", "0576|0577"), true),
            (USER_RULE.replace("0577", "0579"), false),
            (format!("# {USER_RULE}"), false),
            (
                include_str!("../../../pkg/70-blackshark.rules").to_owned(),
                false,
            ),
        ] {
            std::fs::write(&file, &text).unwrap();
            assert_eq!(other_rule(&dirs), expected, "{text}");
        }
    }

    #[test]
    fn our_rule_is_the_one_known_to_work() {
        assert!(RULE.lines().any(|l| l == USER_RULE));
    }

    #[tokio::test]
    async fn install_and_undo() {
        let dir = TempDir::new();
        dir.run(INSTALL).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.rule()).unwrap(), RULE);
        dir.run(REMOVE).await.unwrap();
        assert!(!dir.rule().exists());
        assert!(dir.run(REMOVE).await.is_err(), "nothing left to remove");
    }

    #[tokio::test]
    async fn a_file_that_is_not_ours_is_left_alone() {
        let dir = TempDir::new();
        std::fs::create_dir(dir.0.join("rules.d")).unwrap();
        for text in [USER_RULE.to_owned(), format!("{RULE}\n")] {
            std::fs::write(dir.rule(), &text).unwrap();
            assert!(dir.run(INSTALL).await.is_err());
            assert!(dir.run(REMOVE).await.is_err());
            assert_eq!(std::fs::read_to_string(dir.rule()).unwrap(), text);
        }
    }
}
