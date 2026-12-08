use super::interpolate_document;

#[test]
fn a_mount_variable_set_to_nothing_is_refused_as_an_unset_one_is() {
    let document =
        toml::from_str::<toml::Value>("[[agents.mounts]]\nsource = \"${DL}/\"\nat = \"/d\"\n")
            .expect("the fixture parses");
    let checked = |value: Option<&str>| {
        let mut copy = document.clone();
        interpolate_document(&mut copy, &mut |_| Ok(value.map(ToOwned::to_owned)))
            .map_err(|error| error.to_string())
    };
    let refused = "agents.mounts: the variable `DL` in `source` is not set or is empty".to_owned();

    assert_eq!(
        (checked(None), checked(Some("")), checked(Some("/Users/me"))),
        (Err(refused.clone()), Err(refused), Ok(()))
    );
}

#[test]
fn an_empty_mount_variable_name_reports_empty_placeholder() {
    let mut document =
        toml::from_str::<toml::Value>("[[agents.mounts]]\nsource = \"${}/a\"\nat = \"/d\"\n")
            .expect("the fixture parses");
    let error = interpolate_document(&mut document, &mut |_| Ok(None))
        .expect_err("empty variable name is refused")
        .to_string();

    assert_eq!(
        error,
        "agents.mounts: an empty variable `${}` in `source` is not set"
    );
}
