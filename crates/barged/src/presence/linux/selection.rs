//! Only native X11 sessions use XSync. An Xwayland DISPLAY describes a
//! compatibility server, not the whole Wayland seat.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IdleKind {
    Mutter,
    Wayland,
    X11,
    Logind,
}

impl IdleKind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Mutter => "Mutter IdleMonitor",
            Self::Wayland => "Wayland ext-idle-notify-v1",
            Self::X11 => "X11 XSync IDLETIME",
            Self::Logind => "logind IdleHint",
        }
    }
}

#[derive(Default)]
pub(super) struct SessionEnvironment {
    pub session_type: String,
    pub desktop: String,
    pub wayland_display: bool,
    pub x_display: bool,
}

impl SessionEnvironment {
    pub(super) fn read() -> Self {
        Self {
            session_type: std::env::var("XDG_SESSION_TYPE").unwrap_or_default(),
            desktop: std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default(),
            wayland_display: std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()),
            x_display: std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Probes {
    pub mutter: bool,
    pub wayland: bool,
    pub xsync: bool,
}

impl Probes {
    pub const ALL: Self = Self {
        mutter: true,
        wayland: true,
        xsync: true,
    };

    pub(super) fn disable(&mut self, kind: IdleKind) {
        match kind {
            IdleKind::Mutter => self.mutter = false,
            IdleKind::Wayland => self.wayland = false,
            IdleKind::X11 => self.xsync = false,
            IdleKind::Logind => {}
        }
    }
}

pub(super) fn select(env: &SessionEnvironment, probes: Probes) -> IdleKind {
    // Game Mode can expose DISPLAY even when it exports no Wayland socket.
    // A Mutter bus left behind by another session is not its idle monitor.
    let gamescope = env
        .desktop
        .split(':')
        .any(|desktop| desktop.eq_ignore_ascii_case("gamescope"));
    if probes.mutter && !gamescope {
        return IdleKind::Mutter;
    }
    if probes.wayland && env.wayland_display && env.session_type != "x11" {
        return IdleKind::Wayland;
    }
    if probes.xsync
        && env.x_display
        && (env.session_type == "x11"
            || (env.session_type != "wayland" && !env.wayland_display && !gamescope))
    {
        return IdleKind::X11;
    }
    IdleKind::Logind
}

#[cfg(test)]
mod tests {
    use super::*;
    use IdleKind::{Logind, Mutter, Wayland, X11};

    #[test]
    fn sessions_select_from_protocol_capabilities() {
        let cases = [
            ("GNOME", "wayland", true, true, true, true, true, Mutter),
            ("GNOME", "x11", false, true, true, false, true, Mutter),
            ("KDE", "wayland", true, true, false, true, true, Wayland),
            ("KDE", "x11", true, true, false, true, true, X11),
            ("sway", "", true, true, false, true, true, Wayland),
            (
                "Hyprland", "wayland", true, true, false, true, true, Wayland,
            ),
            ("XFCE", "", false, true, false, false, true, X11),
            ("XFCE", "tty", false, true, false, false, true, X11),
            // Gamescope 3.17.0 does not register ext_idle_notifier_v1.
            // Xwayland's DISPLAY is insufficient even without a Wayland socket.
            (
                "gamescope",
                "wayland",
                true,
                true,
                false,
                false,
                true,
                Logind,
            ),
            ("gamescope", "", false, true, true, false, true, Logind),
            // A build that advertises the global can use Wayland notifications.
            (
                "gamescope",
                "wayland",
                true,
                true,
                false,
                true,
                true,
                Wayland,
            ),
            ("", "", false, false, false, false, false, Logind),
        ];
        for (desktop, session_type, wayland_display, x_display, mutter, wayland, xsync, expected) in
            cases
        {
            let env = SessionEnvironment {
                desktop: desktop.into(),
                session_type: session_type.into(),
                wayland_display,
                x_display,
            };
            assert_eq!(
                select(
                    &env,
                    Probes {
                        mutter,
                        wayland,
                        xsync
                    }
                ),
                expected,
                "{desktop} {session_type}"
            );
        }
    }

    #[test]
    fn display_failures_advance_to_the_next_eligible_source() {
        let env = SessionEnvironment {
            desktop: "GNOME".into(),
            session_type: "wayland".into(),
            wayland_display: true,
            x_display: true,
        };
        let mut probes = Probes::ALL;
        assert_eq!(select(&env, probes), Mutter);
        probes.disable(Mutter);
        assert_eq!(select(&env, probes), Wayland);
        probes.disable(Wayland);
        assert_eq!(select(&env, probes), Logind);

        let env = SessionEnvironment {
            session_type: "x11".into(),
            ..env
        };
        assert_eq!(select(&env, probes), X11);
        probes.disable(X11);
        assert_eq!(select(&env, probes), Logind);
    }
}
