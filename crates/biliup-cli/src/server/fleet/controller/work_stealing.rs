//! A heartbeat with a free download slot is a request for work. Only the node probes platforms.
use super::{Controller, DispatchError, dispatch::heartbeat_status};
use crate::server::fleet::{
    assignments, now_ms,
    placement::{self, Needs},
};
use std::collections::HashMap;

impl Controller {
    pub(super) async fn claim_on_heartbeat(&self, id: i64, seq: u64) -> Result<(), DispatchError> {
        // No new protocol frame or polling loop: the node already reports available slots.
        if !self.live.lock().unwrap().get(&id).is_some_and(|n| {
            n.seq == seq
                && n.proto >= super::protocol::AUTO_ROOMS_SINCE
                && n.summary
                    .as_ref()
                    .is_some_and(|s| s.pools.download.occupied < s.pools.download.capacity)
        }) {
            return Ok(());
        }
        let guard = self.dispatch.lock().await;
        let rooms = assignments::automatic_rooms(&self.pool).await?;
        if rooms.is_empty() {
            return Ok(());
        }
        let candidates = self.placement_candidates().await?;
        let Some(node) = candidates
            .iter()
            .find(|c| c.id == id && c.dynamic && !c.removing && placement::free_slots(c) > 0)
        else {
            return Ok(());
        };
        let templates: HashMap<_, _> = assignments::list_templates(&self.pool)
            .await?
            .into_iter()
            .map(|t| (t.id, t.spec.account_mid))
            .collect();
        let now = now_ms();
        let fits = |n: &placement::Candidate, r: &assignments::Room| {
            placement::check(
                n,
                Needs {
                    hooks: r.spec.has_hooks(),
                    account: r
                        .template_id
                        .and_then(|t| templates.get(&t).copied().flatten()),
                    labels: &r.required_labels,
                },
            )
            .is_ok()
        };
        // Drain the waiting queue first, in batches bounded by the requesting node's capacity.
        let mut claims: Vec<_> = rooms
            .iter()
            .filter(|r| r.holder().is_none() && fits(node, r))
            .take(placement::free_slots(node))
            .collect();
        if claims.is_empty() {
            let live = self.live.lock().unwrap();
            let steal = rooms.iter().find(|r| {
                let Some(owner) = r.node_id else { return false };
                if owner == id || r.releasing_node_id.is_some() || !fits(node, r) {
                    return false;
                }
                let Some(donor) = candidates
                    .iter()
                    .find(|c| c.id == owner && c.dynamic && !c.removing)
                else {
                    return false;
                };
                // Prefer locality. An idle room only moves away from a full or clearly more loaded owner.
                (placement::free_slots(donor) == 0
                    || donor.assigned_rooms > node.assigned_rooms + 1
                    || !fits(donor, r))
                    && live.get(&owner).is_some_and(|n| {
                        n.online(now)
                            && n.held.get(&r.id) == Some(&r.epoch)
                            && heartbeat_status(n, &r.spec.url) == Some("Idle")
                    })
            });
            claims.extend(steal);
        }
        if claims.is_empty() {
            return Ok(());
        }
        let recipient = claims[0].node_id.unwrap_or(id); // donor releases first; waiting rooms go straight to the requester
        for room in claims {
            assignments::assign_with_policy(
                &self.pool,
                room.id,
                Some(id),
                self.current_version(),
                now,
                None,
                room.node_id.is_some(),
            )
            .await?;
        }
        drop(guard);
        self.push_many([Some(recipient)]).await;
        Ok(())
    }
}
