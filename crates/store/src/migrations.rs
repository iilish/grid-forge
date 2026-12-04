pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

#[cfg(test)]
mod tests {
    use sqlx::migrate::MigrationType;

    #[test]
    fn embeds_expected_migrations() {
        let migrations = &super::MIGRATOR.migrations;

        assert_eq!(migrations.len(), 4);
        assert_eq!(migrations[0].version, 1);
        assert_eq!(migrations[0].migration_type, MigrationType::ReversibleUp);
        assert_eq!(migrations[1].migration_type, MigrationType::ReversibleDown);
        assert_eq!(migrations[2].version, 2);
        assert_eq!(migrations[2].migration_type, MigrationType::ReversibleUp);
        assert_eq!(migrations[3].migration_type, MigrationType::ReversibleDown);
    }
}
