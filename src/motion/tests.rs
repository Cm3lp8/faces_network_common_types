use super::*;

fn entry(n: u128, recipe: &[u8]) -> (Uuid, Extension) {
    (
        Uuid::from_u128(n),
        Extension {
            document_revision: 3,
            edit_revision: 4,
            recipe: recipe.into(),
        },
    )
}

#[test]
fn old_bytes_are_a_separate_section_and_unknown_program_stays_opaque() {
    let v2 = [1, 2, 3, 4, 0, 1];
    let entries = Extensions::from([entry(7, br#"{"version":12,"more":"future"}"#)]);
    for source in [Channel::Catalogue, Channel::Direct, Channel::Delta] {
        let wire = source.encode(&v2, &entries).unwrap();
        assert_eq!(
            source.decode(&wire).unwrap(),
            (v2.as_slice(), entries.clone())
        );
        for i in 0..wire.len() {
            assert!(source.decode(&wire[..i]).is_err());
        }
        let mut bad = wire.clone();
        bad.push(0);
        assert!(source.decode(&bad).is_err());
        for other in [Channel::Catalogue, Channel::Direct, Channel::Delta] {
            assert_eq!(other.decode(&wire).is_ok(), source == other);
        }
        let mut huge = wire;
        huge[5..9].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(source.decode(&huge).is_err());
    }
}

#[test]
fn strict_boundaries_on_program_header_and_manifest() {
    let mut entries = Extensions::from([entry(1, &vec![0; MAX_RECIPE])]);
    let c = Channel::Catalogue;
    let len = MANIFEST_LIMIT - 11 - ROW_HEADER - MAX_RECIPE;
    let bytes = c.encode(&vec![1; len], &entries).unwrap();
    assert_eq!(bytes.len(), MANIFEST_LIMIT);
    assert_eq!(c.decode(&bytes).unwrap().1, entries);
    assert!(c.encode(&vec![1; len + 1], &entries).is_err());
    entries.values_mut().next().unwrap().recipe.push(0);
    assert!(c.encode(&[1], &entries).is_err());
    assert!(c.encode(&[1], &Extensions::new()).is_err());
    assert!(Channel::Direct.encode(&[1], &Extensions::new()).is_ok());
    let two = Extensions::from([entry(1, &[1]), entry(2, &[2])]);
    assert!(Channel::Direct.encode(&[1], &two).is_err());
    let mut wire = Channel::Delta.encode(&[1], &two).unwrap();
    wire[12 + ROW_HEADER + 1 + 15] = 1;
    assert!(Channel::Delta.decode(&wire).is_err());
}
