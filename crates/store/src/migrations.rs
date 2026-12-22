pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

#[cfg(test)]
mod tests {
    use sqlx::migrate::MigrationType;

    #[test]
    fn embeds_expected_migrations() {
        let migrations = &super::MIGRATOR.migrations;

        assert_eq!(migrations.len(), 10);
        for version in 1..=5i64 {
            let index = (version as usize - 1) * 2;
            assert_eq!(migrations[index].version, version);
            assert_eq!(
                migrations[index].migration_type,
                MigrationType::ReversibleUp
            );
            assert_eq!(
                migrations[index + 1].migration_type,
                MigrationType::ReversibleDown
            );
        }
    }
}
