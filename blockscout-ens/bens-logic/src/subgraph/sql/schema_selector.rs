// SPDX-License-Identifier: LicenseRef-Blockscout

use sqlx::PgPool;

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Deployment {
    pub subgraph_name: String,
    pub schema_name: String,
    pub net_version: i64,
}

/// Subgraphs that have no deployment yet (`graph create` without a successful
/// `graph deploy`) or whose deployment schema was dropped are skipped: inner
/// joins keep them from producing NULL schema names and failing the whole query.
pub async fn get_deployments(pool: &PgPool) -> Result<Vec<Deployment>, sqlx::Error> {
    sqlx::query_as!(
        Deployment,
        r#"
    select
        s.name as "subgraph_name!",
        ds.name as "schema_name!",
        c.net_version::BIGINT as "net_version!"
    from subgraphs.subgraph s
    join subgraphs.subgraph_version sv on sv.subgraph = s.id
    join public.deployment_schemas ds on sv.deployment = ds.subgraph
    join public.chains c on ds.network = c.name
    order by ds.created_at
    "#,
    )
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[sqlx::test(migrations = "tests/migrations")]
    async fn skips_subgraphs_without_deployment(pool: PgPool) {
        // `graph create` adds a subgraph name with no version yet
        sqlx::query(
            r#"
            INSERT INTO subgraphs.subgraph (id, name, current_version, pending_version, created_at, vid, block_range)
            VALUES ('aaaa0000000000000000000000000001', 'created-not-deployed', NULL, NULL, 1764000000, 100, '[-1,)')
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        // a version whose deployment schema has been dropped (e.g. `graphman unused remove`)
        sqlx::query(
            r#"
            INSERT INTO subgraphs.subgraph (id, name, current_version, pending_version, created_at, vid, block_range)
            VALUES ('aaaa0000000000000000000000000002', 'deployment-removed', 'bbbb0000000000000000000000000002', NULL, 1764000000, 101, '[-1,)')
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"
            INSERT INTO subgraphs.subgraph_version (id, subgraph, deployment, created_at, vid, block_range)
            VALUES ('bbbb0000000000000000000000000002', 'aaaa0000000000000000000000000002', 'Qm_removed', 1764000000, 100, '[-1,)');
            "#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let mut names = get_deployments(&pool)
            .await
            .expect("incomplete subgraphs must not fail the query")
            .into_iter()
            .map(|d| d.subgraph_name)
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            vec![
                "ens-subgraph",
                "genome-subgraph",
                "yet-another-ens-subgraph"
            ]
        );
    }
}
