//! Host binding tests: a run's setup takes the menu's selection.

use workshop_menu::{CatalogBus, MenuBus};
use workshop_registry::Registry;

use crate::agents::selected_model;

#[test]
fn a_runs_setup_takes_the_menus_selection() {
    let registry = Registry::new();
    assert_eq!(
        selected_model(&registry),
        None,
        "an unregistered menu serves no selection"
    );

    let catalog = CatalogBus::new();
    let menu = MenuBus::new(catalog.clone(), None);
    let _menu_guards = workshop_menu::register(&registry, &catalog, &menu);
    assert_eq!(
        selected_model(&registry),
        None,
        "a registered menu with nothing selected still serves no selection"
    );

    catalog.publish(vec![serde_json::json!({ "id": "test-model" })]);
    menu.set_selected("test-model")
        .expect("the id is in the catalog");

    assert_eq!(selected_model(&registry), Some("test-model".to_owned()));
}
