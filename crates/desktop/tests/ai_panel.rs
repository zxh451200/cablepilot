use cablepilot_core::ai::AiToolRegistry;
use cablepilot_desktop::views::ai::parse_cut_parameters;

#[test]
fn cut_parameters_keep_decimal_strings_and_defaults() {
    let params = parse_cut_parameters("100.25", "3", "0.3", "5", "").unwrap();
    assert_eq!(params["length_m"], "100.25");
    assert_eq!(params["quantity"], 3);
    assert_eq!(params["heuristic"], "best_fit");
    assert_eq!(params["loss_per_cut_m"], "0.3");
    assert_eq!(params["min_sellable_remnant_m"], "5");
}

#[test]
fn cut_parameters_reject_invalid_values() {
    assert!(parse_cut_parameters("0", "1", "", "", "").is_err());
    assert!(parse_cut_parameters("100", "0", "", "", "").is_err());
    assert!(parse_cut_parameters("100", "1", "-1", "", "").is_err());
    assert!(parse_cut_parameters("100", "1", "", "", "unknown").is_err());
}

#[test]
fn optional_cut_parameters_are_omitted_for_service_defaults() {
    let params = parse_cut_parameters("100", "1", "", "", "first_fit").unwrap();
    assert!(params.get("loss_per_cut_m").is_none());
    assert!(params.get("min_sellable_remnant_m").is_none());
    assert_eq!(params["heuristic"], "first_fit");
}

#[test]
fn catalog_contains_only_registered_read_only_tools() {
    let catalog = AiToolRegistry::catalog();
    assert_eq!(catalog.len(), 5);
    assert!(catalog.iter().all(|tool| tool.read_only));
    assert!(catalog.iter().all(|tool| !tool.name.is_empty()));
}
