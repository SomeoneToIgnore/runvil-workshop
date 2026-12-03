use super::check_mount_variables;

#[test]
fn a_mount_variable_set_to_nothing_is_refused_as_an_unset_one_is() {
    let document =
        toml::from_str::<toml::Value>("[[agents.mounts]]\nsource = \"${DL}/\"\nat = \"/d\"\n")
            .expect("the fixture parses");
    let checked = |value: Option<&str>| {
        check_mount_variables(&document, &mut |_| Ok(value.map(ToOwned::to_owned)))
            .map_err(|error| error.to_string())
    };
    let refused = "agents.mounts: the variable DL in `source` is not set or is empty".to_owned();

    assert_eq!(
        (checked(None), checked(Some("")), checked(Some("/Users/me"))),
        (Err(refused.clone()), Err(refused), Ok(()))
    );
}
