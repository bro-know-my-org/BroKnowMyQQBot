use plugin_api::{Audience, ManifestError, PluginManifest, QqGroupPanel};

const PANEL: &str = include_str!("../../../test-data/bpp/manifest-qq-group-panel.toml");
const OLD: &str = include_str!("../../../test-data/bpp/manifest-valid.toml");

#[test]
fn panel_is_optional_and_does_not_select_a_wasm_handler_or_grant_actions() {
    let mut old = PluginManifest::from_toml(OLD).unwrap();
    assert_eq!(old.commands[0].qq_group_panel, None);
    old.commands[0].name = "/旧命令".into();
    old.commands[0].description = "原帮助文案\n".repeat(20);
    old.validate().unwrap();
    assert!(!toml::to_string(&old).unwrap().contains("qq_group_panel"));

    let manifest = PluginManifest::from_toml(PANEL).unwrap();
    assert_eq!(
        manifest.commands[0].qq_group_panel,
        Some(QqGroupPanel::default())
    );
    assert_eq!(
        manifest
            .requested_capabilities()
            .into_iter()
            .collect::<Vec<_>>(),
        ["message.reply"]
    );
    assert!(!manifest.uses_qq_rich_messages());
    assert!(!manifest.uses_http_transfers());
    assert_eq!(
        PluginManifest::from_toml(&toml::to_string(&manifest).unwrap()).unwrap(),
        manifest
    );
}

#[test]
fn panel_requires_bpp_1_10_even_for_patch_ranges_and_old_packages_must_match_host() {
    for range in [">=1.0,<2", "^1.9", ">1.9.999,<2"] {
        assert!(matches!(
            PluginManifest::from_toml(&PANEL.replace(">=1.10,<2", range)),
            Err(ManifestError::FeatureRequiresProtocol110)
        ));
    }
    for range in ["~1.9", ">=1.0,<1.10", ">=1.11"] {
        assert!(matches!(
            PluginManifest::from_toml(&OLD.replace(">=1.0,<2.0", range)),
            Err(ManifestError::IncompatibleProtocol { .. })
        ));
    }
}

#[test]
fn panel_requires_a_group_message_subscription() {
    for change in ["private", "channel"] {
        assert!(matches!(
            PluginManifest::from_toml(&PANEL.replace("\"group\"", &format!("\"{change}\""))),
            Err(ManifestError::MissingPanelSubscription)
        ));
    }
    let mut manifest = PluginManifest::from_toml(PANEL).unwrap();
    manifest.subscriptions[0].scopes.clear();
    manifest.validate().unwrap();
    manifest.subscriptions[0].event = "notice.received".into();
    assert!(matches!(
        manifest.validate(),
        Err(ManifestError::MissingPanelSubscription)
    ));
    manifest.subscriptions.clear();
    assert!(manifest.validate().is_err());
}

#[test]
fn only_public_or_explicitly_admin_only_commands_can_be_listed() {
    let mut manifest = PluginManifest::from_toml(PANEL).unwrap();
    for audience in [
        Audience::Public,
        Audience::Admin,
        Audience::Owner,
        Audience::Hidden,
        Audience::DevDiagnostic,
    ] {
        for only_admin in [false, true] {
            manifest.commands[0].audience = audience;
            manifest.commands[0]
                .qq_group_panel
                .as_mut()
                .unwrap()
                .only_admin = only_admin;
            assert_eq!(
                manifest.validate().is_ok(),
                audience == Audience::Public || (audience == Audience::Admin && only_admin)
            );
        }
    }
}

#[test]
fn panel_validates_the_displayed_text_without_changing_help_or_aliases() {
    let mut manifest = PluginManifest::from_toml(PANEL).unwrap();
    let command = &mut manifest.commands[0];
    command.aliases = vec!["别名".repeat(10)];
    command.name = "查反馈查反馈AB".into();
    command.description = "测".repeat(15);
    manifest.validate().unwrap();
    for name in [
        "查反馈查反馈ABC",
        "/ping",
        "help?",
        "a*b",
        "a\u{7f}",
        " ",
        "a b",
    ] {
        manifest.commands[0].name = name.into();
        assert!(manifest.validate().is_err());
    }
    manifest.commands[0].name = "ping".into();
    for description in [
        "",
        "  ",
        "a\nb",
        "a\u{7f}",
        &format!("{}a", "测".repeat(15)),
    ] {
        manifest.commands[0].description = description.into();
        assert!(manifest.validate().is_err());
    }
    manifest.commands[0]
        .qq_group_panel
        .as_mut()
        .unwrap()
        .description = Some("short".into());
    manifest.validate().unwrap();
    let help = "valid help";
    manifest.commands[0].description = help.into();
    for (description, valid) in [
        ("a".repeat(30), true),
        ("a".repeat(31), false),
        ("\t".into(), false),
        ("　".into(), false),
    ] {
        manifest.commands[0]
            .qq_group_panel
            .as_mut()
            .unwrap()
            .description = Some(description);
        assert_eq!(manifest.validate().is_ok(), valid);
        assert_eq!(manifest.commands[0].description, help);
    }
}

#[test]
fn only_primary_commands_accept_the_strict_panel_table() {
    for value in ["true", "[]", "['short', true]", "{ only_admin = 'yes' }"] {
        let source = PANEL.replace(
            "[commands.qq_group_panel]",
            &format!("qq_group_panel = {value}"),
        );
        assert!(
            matches!(
                PluginManifest::from_toml(&source),
                Err(ManifestError::Toml(_))
            ),
            "{value}"
        );
    }
    for field in ["name", "link", "group_openid", "remark", "panel_id", "type"] {
        let source = PANEL.replace(
            "[commands.qq_group_panel]",
            &format!("[commands.qq_group_panel]\n{field} = 'forbidden'"),
        );
        assert!(matches!(
            PluginManifest::from_toml(&source),
            Err(ManifestError::Toml(_))
        ));
    }
    let nested = PANEL.replace(
        "[commands.qq_group_panel]",
        "[[commands.subcommands]]\nname = 'sub'\n[commands.subcommands.qq_group_panel]",
    );
    assert!(matches!(
        PluginManifest::from_toml(&nested),
        Err(ManifestError::Toml(_))
    ));
}
