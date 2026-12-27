mod goose;
mod m20261118_000001_goose_schema;
mod m20261118_000002_drop_go_tables;

use sea_orm_migration::{MigrationTrait, MigratorTrait};

pub const GOOSE_SCHEMA: &str = "m20261118_000001_goose_schema";
pub const DROP_GO_TABLES: &str = "m20261118_000002_drop_go_tables";

pub struct Migrator;

impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20261118_000001_goose_schema::Migration),
            Box::new(m20261118_000002_drop_go_tables::Migration),
        ]
    }
}

#[cfg(test)]
mod tests {
    use sea_orm_migration::MigratorTrait;
    use serde_json::Value;

    use super::Migrator;

    #[test]
    fn data_version_counts_the_migrations() {
        let manifest: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/monitor.json"
        )))
        .expect("monitor.json is JSON");

        assert_eq!(
            manifest["data_version"],
            Value::from(Migrator::migrations().len())
        );
    }
}
