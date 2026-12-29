//! Runtime pools of a repository.

use carrier_agents::model::{PoolMember, RuntimePool};
use carrier_core::model::Owned;
use carrier_core::Result;
use chrono::Utc;

use super::super::parser::{Parsed, PoolSpec};
use super::{edit, Pass};

impl Pass<'_> {
    pub async fn pools(&mut self, parsed: &[Parsed<PoolSpec>]) -> Result<()> {
        let repository = &self.items.pools;
        for file in parsed {
            let spec = &file.item;
            let existing = repository.get(&spec.id).await?;
            if self.taken(existing.as_ref(), &file.path) {
                continue;
            }
            let source = self.source(file);
            let mut ownership = self.repo.ownership();
            let describe = |pool: &mut RuntimePool| {
                let member = |id: &String| {
                    let known = pool.members.iter().find(|member| member.agent_id == *id).cloned();
                    known.unwrap_or_else(|| PoolMember {
                        agent_id: id.clone(),
                        added_by: Some(format!("repo:{}", source.repo_id)),
                        added_by_name: Some(source.repo_name.clone()),
                        added_at: Some(Utc::now()),
                    })
                };
                pool.members = spec.members.iter().map(member).collect();
                pool.name.clone_from(&spec.name);
                pool.description.clone_from(&spec.description);
                pool.source = Some(source.clone());
                ownership.grants.clone_from(&pool.ownership.grants);
                pool.ownership.clone_from(&ownership);
            };
            let mut describe = describe;
            let mut pool = existing.clone().unwrap_or_default();
            describe(&mut pool);
            if existing.as_ref() == Some(&pool) {
                continue;
            }
            match &existing {
                Some(_) => {
                    let now = Some(Utc::now());
                    edit(&**repository, &spec.id, |pool| {
                        describe(pool);
                        pool.updated_at = now;
                    })
                    .await?;
                }
                None => {
                    pool.id.clone_from(&spec.id);
                    pool.stamp(None, Utc::now());
                    repository.insert(&pool).await?;
                }
            }
            self.out.changed.push(format!("pool:{}", spec.id));
        }
        let wanted = parsed.iter().map(|file| file.item.id.clone()).collect();
        self.prune(repository, &wanted, self.repo.prune).await
    }
}
