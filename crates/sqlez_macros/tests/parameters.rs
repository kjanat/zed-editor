use sqlez_macros::sql;

#[test]
fn numbered_parameters_after_operators() {
    let query = sql!(
        DELETE FROM file_folds WHERE workspace_id = ?1 AND path = ?2;
        INSERT INTO file_folds VALUES (?1, ?2, ?3, ?4);
    );
    let parameters = query
        .split('?')
        .skip(1)
        .map(|suffix| suffix.chars().next())
        .collect::<Vec<_>>();
    assert_eq!(
        parameters,
        ['1', '2', '1', '2', '3', '4'].map(Some),
        "{query}"
    );
}
