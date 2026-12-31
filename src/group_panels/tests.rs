use super::{
    plan::{Change, Inventory, plan},
    *,
};
use serde_json::json;

fn item(name: &str) -> PanelItem {
    PanelItem {
        name: name.into(),
        desc: "description".into(),
        item_type: PanelItemType::Command,
        only_admin: false,
        link: None,
    }
}

fn groups(n: usize) -> Desired {
    (0..n)
        .map(|i| (format!("g{i:04}"), vec![item("ping")]))
        .collect()
}

#[test]
fn explicit_authorization_and_order() {
    let mut qq:crate::config::QqConfig=toml::from_str(r#"
        [[group_panels]]
        adapter_id="qq-official-main"
        group_openids=["a","b"]
        commands=[{plugin_id="p",instance_id="p/a",name="first"},{plugin_id="q",instance_id="q/b",name="second"}]
    "#).unwrap();
    validate(&qq).unwrap();
    let catalog = vec![
        (
            "q".into(),
            "q/b".into(),
            serde_json::from_value(
                json!({"name":"second","qq_group_panel":{"description":"two","only_admin":true}}),
            )
            .unwrap(),
        ),
        (
            "p".into(),
            "p/a".into(),
            serde_json::from_value(json!({"name":"first","description":"one","qq_group_panel":{}}))
                .unwrap(),
        ),
    ];
    let desired_items = desired(&qq.group_panels, "/", &catalog);
    assert_eq!(desired_items["a"], desired_items["b"]);
    assert_eq!(desired_items["a"][0].desc, "one");
    assert!(desired_items["a"][1].only_admin);
    assert!(desired(&qq.group_panels, "!", &catalog).is_empty());
    assert!(desired(&[], "/", &catalog).is_empty());
    qq.group_panels[0].commands.reverse();
    let reversed = desired(&qq.group_panels, "/", &catalog);
    assert_eq!(
        reversed["a"],
        [desired_items["a"][1].clone(), desired_items["a"][0].clone()]
    );
    qq.group_panels[0].commands.reverse();
    let original = qq.group_panels[0].clone();
    qq.group_panels[0].commands[0].instance_id = "other".into();
    let remaining = desired(&qq.group_panels, "/", &catalog);
    assert_eq!(remaining["a"].len(), 1);
    assert_eq!(remaining["a"][0].name, "second");
    qq.group_panels[0] = original.clone();
    qq.group_panels.push(original.clone());
    assert!(validate(&qq).is_err());
    qq.group_panels.pop();
    qq.group_panels[0]
        .commands
        .push(original.commands[0].clone());
    assert!(validate(&qq).is_err());
    qq.group_panels[0] = original;
    qq.group_panels[0].group_openids = vec!["*".into()];
    assert!(validate(&qq).is_err());
}

#[test]
fn limits_and_identity() {
    for (n, expected) in [(20, 1), (21, 2), (999, 50), (1000, 51)] {
        let steps = plan(&Inventory::new(), &groups(n), 0).unwrap();
        assert_eq!(steps.len(), expected);
        let mut targets = Vec::new();
        let mut sizes = BTreeMap::new();
        for step in &steps {
            let (Change::Create(_, batch) | Change::Add(batch)) = &step.change else {
                panic!("unexpected initial change");
            };
            assert!((1..=20).contains(&batch.len()));
            targets.extend(batch.iter().cloned());
            if matches!(step.change, Change::Create(..)) {
                assert!(sizes.insert(&step.marker, 0).is_none());
            }
            *sizes.get_mut(&step.marker).expect("batch before create") += batch.len();
        }
        assert!(sizes.values().all(|size| *size < 1000));
        targets.sort();
        assert_eq!(targets, groups(n).into_keys().collect::<Vec<_>>());
        assert_eq!(
            steps
                .iter()
                .filter(|s| matches!(s.change, Change::Create(..)))
                .count(),
            n.div_ceil(999)
        );
    }
    let mut d = groups(3);
    for items in d.values_mut() {
        items.push(item("help"));
    }
    d.get_mut("g0001").unwrap().reverse();
    d.get_mut("g0002").unwrap()[0].only_admin = true;
    assert_eq!(plan(&Inventory::new(), &d, 0).unwrap().len(), 3);
    assert_eq!(plan(&Inventory::new(), &d, 18).unwrap_err(), (3, 2));
}

#[test]
fn full_capacity_protects_migrating_groups_but_retirement_frees_a_slot() {
    let old = Inventory::from([(
        "owned".into(),
        plan::Owned {
            id: "id".into(),
            items: vec![item("ping")],
            groups: groups(2).into_keys().collect(),
        },
    )]);
    let mut d = groups(2);
    d.insert("g0000".into(), vec![item("other")]);
    assert_eq!(plan(&old, &d, 20).unwrap_err(), (1, 0));
    let d = Desired::from([("new".into(), vec![item("other")])]);
    let steps = plan(&old, &d, 20).unwrap();
    assert!(matches!(steps[0].change, Change::Delete));
    assert!(matches!(steps[1].change, Change::Create(..)));
}

#[test]
fn full_inventory_reuses_and_reclaims_verified_destinations() {
    let owned = |id: &str, name: &str, members: Groups| plan::Owned {
        id: id.into(),
        items: vec![item(name)],
        groups: members,
    };
    let mut old = Inventory::from([(
        "a".into(),
        owned("a", "ping", groups(2).into_keys().collect()),
    )]);
    let mut d = Desired::from([("g0001".into(), vec![item("new")])]);
    let steps = plan(&old, &d, 20).unwrap();
    assert!(matches!(steps[0].change, Change::Remove(_)));
    assert!(matches!(steps[1].change, Change::Replace(_)));
    old.insert("b".into(), owned("b", "new", Groups::from(["b".into()])));
    d.insert("b".into(), vec![item("new")]);
    d.insert("z".into(), vec![item("extra")]);
    let steps = plan(&old, &d, 20).unwrap();
    assert!(matches!(steps[2].change, Change::Add(_)));
    assert!(matches!(steps[3].change, Change::Delete));
    assert!(matches!(steps[4].change, Change::Create(..)));
    let mut d = groups(1000);
    for items in d.values_mut() {
        *items = vec![item("new")];
    }
    let old = Inventory::from([
        (
            "a".into(),
            owned("a", "ping", groups(999).into_keys().collect()),
        ),
        (
            "b".into(),
            owned("b", "ping", Groups::from(["g0999".into()])),
        ),
    ]);
    let steps = plan(&old, &d, 20).unwrap();
    assert_eq!(steps.len(), 2);
    assert!(steps.iter().all(|s| matches!(s.change, Change::Replace(_))));
}
