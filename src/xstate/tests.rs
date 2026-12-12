use super::*;
use xcb::{XidNew, x::Atom};

impl WindowTypes {
    fn new() -> Self {
        Self {
            ty: Atom::new(0x100),
            normal: Atom::new(0x101),
            dialog: Atom::new(0x102),
            drag_n_drop: Atom::new(0x103),
            splash: Atom::new(0x104),
            menu: Atom::new(0x105),
            popup_menu: Atom::new(0x106),
            dropdown_menu: Atom::new(0x107),
            utility: Atom::new(0x109),
            tooltip: Atom::new(0x109),
            combo: Atom::new(0x10a),
        }
    }
}

// The Tronche version of the ICCCM inexplicably leave out all of the `min` fields.
// See the original ICCCM: https://www.x.org/docs/ICCCM/icccm.pdf page 22 (PDF page 27).
struct WmNormalHints {
    fields: [u32; 18],
}
impl From<WmNormalHints> for super::WmNormalHints {
    fn from(value: WmNormalHints) -> Self {
        value.fields.into()
    }
}
impl WmNormalHints {
    fn new() -> Self {
        Self { fields: [0; 18] }
    }
    /// If called after `program_pos`, both positions will be set to the value passed to `user_pos`.
    fn user_pos(mut self, x: u32, y: u32) -> Self {
        self.fields[0] |= WmSizeHintsFlags::UserPosition.bits();
        self.fields[1] = x;
        self.fields[2] = y;
        self
    }
    /// If called after `program_size`, both sizes will be set to the value passed to `user_size`.
    fn user_size(mut self, w: u32, h: u32) -> Self {
        self.fields[0] |= WmSizeHintsFlags::UserSize.bits();
        self.fields[3] = w;
        self.fields[4] = h;
        self
    }
    /// If called after `user_pos`, both positions will be set to the value passed to `program_pos`.
    fn program_pos(mut self, x: u32, y: u32) -> Self {
        self.fields[0] |= WmSizeHintsFlags::ProgramPosition.bits();
        self.fields[1] = x;
        self.fields[2] = y;
        self
    }
    /// If called after `user_size`, both sizes will be set to the value passed to `program_size`.
    fn program_size(mut self, w: u32, h: u32) -> Self {
        self.fields[0] |= WmSizeHintsFlags::ProgramSize.bits();
        self.fields[3] = w;
        self.fields[4] = h;
        self
    }
    fn min_size(mut self, w: u32, h: u32) -> Self {
        self.fields[0] |= WmSizeHintsFlags::ProgramMinSize.bits();
        self.fields[5] = w;
        self.fields[6] = h;
        self
    }
    fn max_size(mut self, w: u32, h: u32) -> Self {
        self.fields[0] |= WmSizeHintsFlags::ProgramMaxSize.bits();
        self.fields[7] = w;
        self.fields[8] = h;
        self
    }
    fn resize_incr(mut self, w: u32, h: u32) -> Self {
        self.fields[0] |= WmSizeHintsFlags::ResizeIncrement.bits();
        self.fields[9] = w;
        self.fields[10] = h;
        self
    }
    /// Each tuple's first number is its numerator and second is its denominator.
    fn _aspect_ratios(mut self, min: (u32, u32), max: (u32, u32)) -> Self {
        self.fields[0] |= WmSizeHintsFlags::AspectRatios.bits();
        self.fields[11] = min.0;
        self.fields[12] = min.1;
        self.fields[13] = max.0;
        self.fields[14] = max.1;
        self
    }
    fn base_size(mut self, w: u32, h: u32) -> Self {
        self.fields[0] |= WmSizeHintsFlags::BaseSize.bits();
        self.fields[15] = w;
        self.fields[16] = h;
        self
    }
    fn win_gravity(mut self, gravity: xcb::x::Gravity) -> Self {
        self.fields[0] |= WmSizeHintsFlags::Gravity.bits();
        self.fields[17] = gravity as _;
        self
    }
}

mod window_role_heuristics {
    use super::WmNormalHints;
    use crate::xstate::{WindowRole, WindowRoleHeuristics, WindowTypes, motif};
    use xcb::x::Gravity;

    #[test]
    fn default() {
        let win_types = WindowTypes::new();
        let win = WindowRoleHeuristics::default();
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Toplevel);
    }

    // https://github.com/Supreeeme/xwayland-satellite/issues/110
    // Popup because _MOTIF_WM_HINTS indicates user cannot interact which the window
    #[test]
    fn ghidra_popup() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .program_pos(221, 589)
            .program_size(133, 28)
            .win_gravity(Gravity::NorthWest);
        let win = WindowRoleHeuristics {
            window_types: vec![win_types.dialog],
            has_transient_for: true,
            motif_wm_hints: Some(motif::Hints::from([0x3_u32, 0, 0, 0, 0])),
            wm_normal_hints: Some(wm_normal_hints.into()),
            wm_class: Some("ghidra-Ghidra".into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Popup);
    }

    // https://github.com/Supreeeme/xwayland-satellite/issues/112
    #[test]
    fn reaper_main_app() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new().program_size(936, 1048);
        let win = WindowRoleHeuristics {
            motif_wm_hints: Some(motif::Hints::from([0x2_u32, 0, 0x11, 0, 0])),
            window_types: vec![win_types.normal],
            wm_normal_hints: Some(wm_normal_hints.into()),
            wm_class: Some("REAPER".into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Toplevel);
    }
    // Originally, `skip_taskbar` was used to check the pop-up status of the dialog, but since then,
    // override_redirect with no NET window type (fallback to NORMAL) is the used heuristic
    #[test]
    fn reaper_dialog() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .program_pos(0, 0)
            .min_size(382, 160)
            .max_size(382, 160);
        let win = WindowRoleHeuristics {
            override_redirect: true,
            wm_normal_hints: Some(wm_normal_hints.into()),
            wm_class: Some("REAPER".into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Popup);
    }

    // https://github.com/Supreeeme/xwayland-satellite/issues/161
    // Popup for specifying the _NET_WM_WINDOW_TYPE_MENU window type
    #[test]
    fn chromium_tooltip() {
        let win_types = WindowTypes::new();
        let win = WindowRoleHeuristics {
            window_types: vec![win_types.menu],
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Popup);
    }

    // https://github.com/Supreeeme/xwayland-satellite/issues/166
    // Popup for specifying the _NET_WM_WINDOW_TYPE_DND window type
    #[test]
    fn discord_dnd() {
        let win_types = WindowTypes::new();
        let win = WindowRoleHeuristics {
            window_types: vec![win_types.drag_n_drop],
            override_redirect: true,
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Popup);
    }

    // https://github.com/Supreeeme/xwayland-satellite/issues/253
    // Popup for specifying the _NET_WM_WINDOW_TYPE_POPUP_MENU window type
    #[test]
    fn git_gui_popup() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .user_pos(0, 0)
            .min_size(1, 1)
            .resize_incr(1, 1);
        let win = WindowRoleHeuristics {
            window_types: vec![win_types.popup_menu],
            override_redirect: true,
            wm_normal_hints: Some(wm_normal_hints.into()),
            wm_class: Some("Menu".into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Popup);
    }

    // Popup for specifying the _NET_WM_WINDOW_TYPE_DROPDOWN_MENU window type
    #[test]
    fn dropdown_menu() {
        let win_types = WindowTypes::new();
        let win = WindowRoleHeuristics {
            window_types: vec![win_types.dropdown_menu],
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Popup);
    }

    // https://github.com/Supreeeme/xwayland-satellite/issues/277
    // _NET_WM_WINDOW_TYPE_UTILITY is more complex. `override_redirect` the effective heuristic
    #[test]
    fn wechat_popup() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .user_pos(2178, 102)
            .user_size(560, 112)
            .min_size(560, 112)
            .max_size(560, 112)
            .resize_incr(2, 2)
            .base_size(0, 0)
            .win_gravity(Gravity::Static);
        let win = WindowRoleHeuristics {
            override_redirect: true,
            has_transient_for: true,
            motif_wm_hints: Some(motif::Hints::from([0x2_u32, 1, 0, 0, 0])),
            window_types: vec![win_types.utility, win_types.normal],
            wm_class: Some("wechat".into()),
            wm_normal_hints: Some(wm_normal_hints.into()),
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Popup);
    }

    // https://github.com/Supreeeme/xwayland-satellite/pull/323
    // Same as above, UTILITY + override_redirect
    #[test]
    fn godot_popup() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .program_pos(2542, 338)
            .program_size(245, 329)
            .min_size(245, 329)
            .max_size(245, 329);
        let win = WindowRoleHeuristics {
            has_transient_for: true,
            wm_normal_hints: Some(wm_normal_hints.into()),
            override_redirect: true,
            window_types: vec![win_types.utility],
            motif_wm_hints: Some(motif::Hints::from([0x2_u32, 0, 0, 0, 0])),
            wm_class: Some("Godot".into()),
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Popup);
    }
    // A UTILITY type can also be a pop-up if the `_MOTIF_WM_HINTS` have no decorations.
    // The above test also meets these conditions, but override_redirect takes precedence.
    #[test]
    fn material_maker_popup() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .program_pos(2453, 413)
            .program_size(340, 400)
            .min_size(340, 400)
            .max_size(340, 400);
        let win = WindowRoleHeuristics {
            has_transient_for: true,
            wm_normal_hints: Some(wm_normal_hints.into()),
            window_types: vec![win_types.utility],
            motif_wm_hints: Some(motif::Hints::from([0x2_u32, 0, 0, 0, 0])),
            wm_class: Some("Material Maker".into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Popup);
    }

    // https://github.com/Supreeeme/xwayland-satellite/issues/294
    // UTILITY types with no MOTIF decorations or override_redirect should be top-levels.
    #[test]
    fn ardour_vst3_plugin() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .program_pos(0, 0)
            .min_size(1190, 769)
            .max_size(1190, 769)
            .win_gravity(Gravity::NorthWest);
        let win = WindowRoleHeuristics {
            window_types: vec![win_types.utility],
            wm_normal_hints: Some(wm_normal_hints.into()),
            wm_class: Some("Ardour-8.12.0".into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Toplevel);
    }
    #[test]
    fn ardour_midi_setup_dialog() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .program_pos(0, 0)
            .min_size(633, 397)
            .win_gravity(Gravity::NorthWest);
        let win = WindowRoleHeuristics {
            has_transient_for: true,
            window_types: vec![win_types.utility],
            wm_normal_hints: Some(wm_normal_hints.into()),
            wm_class: Some("Ardour-8.12.0".into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Toplevel);
    }

    // https://github.com/Supreeeme/xwayland-satellite/issues/383
    // UTILITY types which can be resized (min_size != max_size) should be top-level
    #[test]
    fn davinci_resolve_transcription() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .user_pos(4225, 154)
            .user_size(660, 657)
            .min_size(660, 590)
            .win_gravity(Gravity::Static);
        let win = WindowRoleHeuristics {
            has_transient_for: true,
            motif_wm_hints: Some(motif::Hints::from([0x2_u32, 0x1, 0, 0, 0])),
            window_types: vec![win_types.utility, win_types.normal],
            wm_normal_hints: Some(wm_normal_hints.into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Toplevel);
    }

    // https://github.com/Supreeeme/xwayland-satellite/issues/542
    // Steam Input uses a non-resizable utility window with no decor for the OSK
    #[test]
    fn steam_input_osk() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .user_pos(1055, 927)
            .min_size(1280, 360)
            .max_size(1280, 360);
        let win = WindowRoleHeuristics {
            override_redirect: false,
            has_transient_for: false,
            motif_wm_hints: Some(motif::Hints::from([0x2_u32, 0, 0, 0, 0])),
            window_types: vec![win_types.utility],
            wm_class: Some("steamwebhelper".into()),
            wm_normal_hints: Some(wm_normal_hints.into()),
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Toplevel);
    }

    // https://github.com/Supreeeme/xwayland-satellite/issues/356
    // Popup for specifying the _NET_WM_WINDOW_TYPE_COMBO window type
    #[test]
    fn fcitx5_popup() {
        let win_types = WindowTypes::new();
        let win = WindowRoleHeuristics {
            window_types: vec![win_types.combo],
            override_redirect: true,
            wm_class: Some("fcitx".into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Popup);
    }

    // https://github.com/Supreeeme/xwayland-satellite/pull/293
    // Yabridge has dropdowns which expect to be pop-ups but does not express that clearly through
    // its X properties (which are not even consistent across WINE versions).
    #[test]
    fn yabridge_vst_menu() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .program_pos(1920, 0)
            .min_size(307, 700)
            .max_size(307, 700)
            .win_gravity(Gravity::Static);
        let win = WindowRoleHeuristics {
            window_types: vec![win_types.normal],
            motif_wm_hints: Some(motif::Hints::from([0x3_u32, 0x24, 0, 0, 0])),
            wm_normal_hints: Some(wm_normal_hints.into()),
            wm_class: Some("yabridge-host.exe.so".into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Popup);
    }
    // Several Steam games running through WINE set WM_HINTS and _MOTIF_WM_HINTS identically to
    // Yabridge (the properties checked for by a previous fix) but which expect to be top-level.
    // See also https://github.com/Supreeeme/xwayland-satellite/issues/365 for more examples.
    #[test]
    fn steam_pixel_composer() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .program_pos(2387, 267)
            .min_size(1600, 800)
            .max_size(1600, 800)
            .win_gravity(Gravity::Static);
        let win = WindowRoleHeuristics {
            window_types: vec![win_types.normal],
            motif_wm_hints: Some(motif::Hints::from([0x3_u32, 0x24, 0, 0, 0])),
            wm_normal_hints: Some(wm_normal_hints.into()),
            wm_class: Some("steam_app_2299510".into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Toplevel);
    }
    #[test]
    fn battlenet_login() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .program_pos(2173, -19 as _)
            .min_size(362, 645)
            .max_size(362, 645)
            .win_gravity(Gravity::Static);
        let win = WindowRoleHeuristics {
            window_types: vec![win_types.normal],
            motif_wm_hints: Some(motif::Hints::from([0x3_u32, 0x2c, 0, 0, 0])),
            wm_normal_hints: Some(wm_normal_hints.into()),
            wm_class: Some("battle.net.exe".into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Toplevel);
    }
    // https://github.com/Supreeeme/xwayland-satellite/issues/365
    #[test]
    fn wallpaper_engine() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .program_pos(1920, 0)
            .win_gravity(Gravity::Static);
        let win = WindowRoleHeuristics {
            window_types: vec![win_types.normal],
            motif_wm_hints: Some(motif::Hints::from([0x3_u32, 0x3e, 0, 0, 0])),
            wm_normal_hints: Some(wm_normal_hints.into()),
            wm_class: Some("steam_app_431960".into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Toplevel);
    }

    // https://github.com/Supreeeme/xwayland-satellite/issues/280
    // _NET_WM_WINDOW_TYPE_DIALOG is a pop-up if it has a TRANSIENT_FOR window and no Motif decor
    #[test]
    fn clip_studio_paint_menu() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .program_pos(0, 1080)
            .min_size(363, 801)
            .max_size(363, 801)
            .win_gravity(Gravity::Static);
        let win = WindowRoleHeuristics {
            motif_wm_hints: Some(motif::Hints::from([0x3_u32, 0x24, 0, 0, 0])),
            window_types: vec![win_types.dialog],
            has_transient_for: true,
            wm_normal_hints: Some(wm_normal_hints.into()),
            wm_class: Some("clipstudiopaint.exe".into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Popup);
    }

    // https://github.com/Supreeeme/xwayland-satellite/issues/307
    // Same logic as above
    #[test]
    fn davinci_resolve_timeline_menu() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .user_pos(686, 642)
            .user_size(992, 740)
            .min_size(992, 740)
            .max_size(992, 740)
            .resize_incr(2, 2)
            .base_size(-2 as _, -2 as _)
            .win_gravity(Gravity::Static);
        let win = WindowRoleHeuristics {
            has_transient_for: true,
            motif_wm_hints: Some(motif::Hints::from([0x2_u32, 0x1, 0, 0, 0])),
            window_types: vec![win_types.dialog, win_types.normal],
            wm_class: Some("resolve".into()),
            wm_normal_hints: Some(wm_normal_hints.into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Popup);
    }

    // https://github.com/Supreeeme/xwayland-satellite/issues/470
    // A DIALOG with TRANSIENT_FOR and no Motif decorations which is resizable
    // (min_size != max_size) should be a top-level, mirroring the UTILITY fix in #383.
    // Otherwise the popup parent resolves to a hidden WM_CLIENT_LEADER and the
    // window never appears (e.g. DaVinci Resolve's Project Manager).
    // Window attributes are taken from the full xprop posted in #470 (DIALOG +
    // NORMAL window types, _MOTIF_WM_HINTS decorations=0, resizable normal hints).
    #[test]
    fn davinci_resolve_project_manager() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .user_pos(978, 270)
            .user_size(1884, 1620)
            .min_size(910, 640)
            .max_size(2880, 1620)
            .win_gravity(Gravity::Static);
        let win = WindowRoleHeuristics {
            has_transient_for: true,
            motif_wm_hints: Some(motif::Hints::from([0x2_u32, 0x1, 0, 0, 0])),
            window_types: vec![win_types.dialog, win_types.normal],
            wm_normal_hints: Some(wm_normal_hints.into()),
            wm_class: Some("resolve".into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Toplevel);
    }

    // https://github.com/Supreeeme/xwayland-satellite/pull/390
    // With Motif decorations, even a dialog with TRANSIENT_FOR is better treated as a top-level
    #[test]
    fn krita_color_picker() {
        let win_types = WindowTypes::new();
        let wm_normal_hints = WmNormalHints::new()
            .user_pos(794, 234)
            .user_size(505, 490)
            .min_size(371, 356)
            .win_gravity(Gravity::Static);
        let win = WindowRoleHeuristics {
            has_transient_for: true,
            motif_wm_hints: Some(motif::Hints::from([0x3, 0x26, 0x1e, 0x0, 0x0])),
            window_types: vec![win_types.dialog, win_types.normal],
            wm_class: Some("krita".into()),
            wm_normal_hints: Some(wm_normal_hints.into()),
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Toplevel);
    }

    #[test]
    fn splash_screen() {
        let win_types = WindowTypes::new();
        let win = WindowRoleHeuristics {
            window_types: vec![win_types.splash],
            ..Default::default()
        };
        assert_eq!(win.guess_window_role(&win_types), WindowRole::Splash);
    }
}

mod hint_parsing {
    use super::*;

    #[test]
    fn empty_motif_hints() {
        assert_eq!(motif::Hints::from([0u32; 5]), motif::Hints::default());
    }

    #[test]
    fn truncated_motif_hints() {
        let both = motif::Hints::from([0x3, 0, 0, 0, 0]);
        assert_eq!(both.functions, Some(motif::Functions::empty()));
        assert_eq!(both.decorations, Some(motif::Decorations::empty()));

        let functions_only = motif::Hints::from([0x1, 0, 0, 0, 0]);
        assert_eq!(functions_only.functions, Some(motif::Functions::empty()));
        assert_eq!(functions_only.decorations, None);

        let decorations_only = motif::Hints::from([0x2, 0, 0, 0, 0]);
        assert_eq!(decorations_only.functions, None);
        assert_eq!(
            decorations_only.decorations,
            Some(motif::Decorations::empty())
        );
    }

    #[test]
    fn empty_wm_normal_hints() {
        assert_eq!(
            crate::xstate::WmNormalHints::from([0u32; 18]),
            crate::xstate::WmNormalHints::default()
        );
    }

    #[test]
    fn truncated_wm_normal_hints() {
        let min_flag_only = crate::xstate::WmNormalHints::from([
            16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ]);
        assert_eq!(
            min_flag_only.min_size,
            Some(crate::xstate::WinSize {
                width: 0,
                height: 0
            })
        );
        assert_eq!(min_flag_only.max_size, None);

        let max_flag_only = crate::xstate::WmNormalHints::from([
            32, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ]);
        assert_eq!(max_flag_only.min_size, None);
        assert_eq!(
            max_flag_only.max_size,
            Some(crate::xstate::WinSize {
                width: 0,
                height: 0
            })
        );

        let missing_min_height = crate::xstate::WmNormalHints::from([
            0x10, 0, 0, 0, 0, 800, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ]);
        assert_eq!(
            missing_min_height.min_size,
            Some(crate::xstate::WinSize {
                width: 800,
                height: 0
            })
        );

        let missing_max_height = crate::xstate::WmNormalHints::from([
            0x30, 0, 0, 0, 0, 800, 600, 1920, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ]);
        assert_eq!(
            missing_max_height.min_size,
            Some(crate::xstate::WinSize {
                width: 800,
                height: 600,
            })
        );
        assert_eq!(
            missing_max_height.max_size,
            Some(crate::xstate::WinSize {
                width: 1920,
                height: 0
            })
        );
    }

    #[test]
    fn empty_wm_hints() {
        let hints = crate::xstate::WmHints::from([0u32; 9]);
        assert_eq!(hints.window_group, None);
        assert!(hints.accepts_input);
    }

    #[test]
    fn truncated_wm_hints() {
        let no_input = crate::xstate::WmHints::from([1, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(no_input.window_group, None);
        assert!(!no_input.accepts_input);

        let group_flag_only = crate::xstate::WmHints::from([64, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(group_flag_only.window_group, Some(xcb::x::Window::new(0)));
        assert!(group_flag_only.accepts_input);
    }

    #[test]
    fn valid_motif_hints() {
        let hints = motif::Hints::from([0x3, 0x1, 0x2, 0, 0]);
        assert_eq!(hints.functions, Some(motif::Functions::All));
        assert_eq!(hints.decorations, Some(motif::Decorations::Border));
    }

    #[test]
    fn partial_motif_hints() {
        let hints = motif::Hints::from([0x3, 0x1, 0, 0, 0]);
        assert_eq!(hints.functions, Some(motif::Functions::All));
        assert_eq!(hints.decorations, Some(motif::Decorations::empty()));
    }

    #[test]
    fn valid_wm_normal_hints() {
        let hints = crate::xstate::WmNormalHints::from([
            0x30, 0, 0, 0, 0, 800, 600, 1920, 1080, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ]);
        assert_eq!(
            hints.min_size,
            Some(crate::xstate::WinSize {
                width: 800,
                height: 600
            })
        );
        assert_eq!(
            hints.max_size,
            Some(crate::xstate::WinSize {
                width: 1920,
                height: 1080
            })
        );
    }

    #[test]
    fn partial_wm_normal_hints() {
        let hints = crate::xstate::WmNormalHints::from([
            0x30, 0, 0, 0, 0, 800, 600, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ]);
        assert_eq!(
            hints.min_size,
            Some(crate::xstate::WinSize {
                width: 800,
                height: 600
            })
        );
        assert_eq!(
            hints.max_size,
            Some(crate::xstate::WinSize {
                width: 0,
                height: 0
            })
        );
    }

    #[test]
    fn valid_wm_hints() {
        let hints = crate::xstate::WmHints::from([65, 1, 0, 0, 0, 0, 0, 0, 42]);
        assert_eq!(hints.window_group, Some(xcb::x::Window::new(42)));
        assert!(hints.accepts_input);

        let no_input = crate::xstate::WmHints::from([1, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(no_input.window_group, None);
        assert!(!no_input.accepts_input);
    }

    #[test]
    fn partial_wm_hints() {
        let hints = crate::xstate::WmHints::from([65, 1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(hints.window_group, Some(xcb::x::Window::new(0)));
        assert!(hints.accepts_input);
    }
}
