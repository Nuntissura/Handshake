//! The end of presentation objects: released surfaces, retired swapchains, and everything at the destruction of the
//! generation.
//!
//! # When a retired swapchain ends
//!
//! It is destroyed once, when all uses of its images have completed (VUID-vkDestroySwapchainKHR-swapchain-01282): no
//! frame of it is out with a client, the fences of the submissions that rendered into it were observed, the fences of
//! its acquires have signalled, and its presents are known to have ended. What proves the presents is the swapchain's
//! own, never another window's:
//! - With `VK_EXT_swapchain_maintenance1` ([`Retirement::PresentFences`]) every present carries a fence, and the swapchain
//!   may be destroyed "once the fences for all past presents to it have signaled" (VkSwapchainPresentFenceInfoKHR).
//! - Without it ([`Retirement::SuccessorPresent`]) by the rule of the Khronos `swapchain_recreation` sample: the old
//!   swapchain is destroyed when "the first present operation of the new swapchain is done, which means the old swapchain
//!   is no longer being presented". A present of a later swapchain of the same surface is known done when an acquire of
//!   that swapchain hands back the same image and its fence has signalled ("Swapchain Semaphore Reuse": acquiring the
//!   image index again and waiting on its fence establishes that the earlier present has finished).
//! - Without it, also by its own images: a swapchain each of whose presented images was acquired back after its last
//!   present, with the fence of that acquire signalled, has no present left that may run (MT-214 SF-2). The presents
//!   of one image end in order, since the image is acquired again between two of them.
//!
//! A swapchain that was never presented waits for nothing but its work. A host first presents once on a new
//! swapchain and asks [`super::super::VulkanGeneration::prove_presents`] until the image of that present came back,
//! which ends the old swapchain by the first rule and the new one by the second. A surface released without that is
//! kept with its window until shutdown can prove its last presents by reacquisition. A surface ends once it is
//! released and none of its swapchains, fences or acquire semaphores is left.

use super::super::queue::QueueView;
use super::super::VulkanGeneration;
use super::{Note, PresentEnd, PresentFns, Proof, ProofKind, SurfaceEntry, Swapchain, Targets};
use crate::present::SurfaceTarget;
use std::sync::PoisonError;

/// How the presents of a retired swapchain are proven ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Retirement {
    /// By its own present fences (`VK_EXT_swapchain_maintenance1`).
    PresentFences,
    /// By a proven present of a later swapchain of the same surface.
    SuccessorPresent,
}

/// What the end of one retired swapchain waits for, as plain numbers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Standing {
    pub(super) number: u64,
    pub(super) presents: u64,
    pub(super) unproven: u32,
    pub(super) acquiring: u32,
    pub(super) out: u32,
    pub(super) last_use: u64,
    /// Every present of it was proven ended by a re-acquire of its image.
    pub(super) presents_proven: bool,
}

impl Swapchain {
    pub(super) fn standing(&self) -> Standing {
        Standing {
            number: self.number,
            presents: self.presents,
            unproven: self.unproven,
            acquiring: self.acquiring,
            out: self.out,
            last_use: self.last_use,
            presents_proven: self.all_presents_proven(),
        }
    }
}

/// Whether the presents of a swapchain are known to have ended, where `proven_present` is the highest swapchain of its
/// own surface with a present proven ended.
pub(super) fn presents_ended(standing: Standing, rule: Retirement, proven_present: u64) -> bool {
    standing.presents == 0
        || match rule {
            Retirement::PresentFences => standing.unproven == 0,
            Retirement::SuccessorPresent => {
                proven_present > standing.number || standing.presents_proven
            }
        }
}

/// Whether a retired swapchain may be destroyed on a device that is not lost, where submissions up to `observed` were
/// seen completed and `proven_present` is the highest swapchain of its own surface with a present proven ended.
pub(super) fn may_end(
    standing: Standing,
    rule: Retirement,
    observed: u64,
    proven_present: u64,
) -> bool {
    let used = standing.out == 0 && standing.acquiring == 0 && standing.last_use <= observed;
    used && presents_ended(standing, rule, proven_present)
}

/// The swapchain a signalled proof shows a present of ended, if any.
pub(super) const fn proves_present(kind: ProofKind, swapchain: u64) -> Option<u64> {
    match kind {
        ProofKind::Acquire { previous, .. } if previous > 0 => Some(swapchain),
        _ => None,
    }
}

impl SurfaceEntry {
    /// The fence of `proof` has signalled on a device that is not lost (`ended`), or is destroyed without a proof on a
    /// lost and drained one.
    fn settle(&mut self, proof: &Proof, ended: bool) {
        if let Some(swapchain) = self.swapchain_mut(proof.swapchain) {
            match proof.kind {
                ProofKind::Acquire { previous, index } => {
                    swapchain.acquiring = swapchain.acquiring.saturating_sub(1);
                    if let Some(proven) = swapchain.proven_of.get_mut(index as usize).filter(|_| ended) {
                        *proven = (*proven).max(previous);
                    }
                }
                ProofKind::Present => swapchain.unproven = swapchain.unproven.saturating_sub(1),
            }
        }
        if let Some(number) = proves_present(proof.kind, proof.swapchain).filter(|_| ended) {
            self.proven_present = self.proven_present.max(number);
        }
    }
}

impl VulkanGeneration {
    /// For injection the lane and WSI writer exclude new operations. At destruction
    /// the generation is exclusively owned. A pending fence needs another owner poll.
    pub(in crate::vulkan) fn presentation_settled(&self, observed: u64) -> bool {
        let Ok(unknown) = self.surfaces.unknown.try_lock() else { return false };
        if !unknown.semaphores.is_empty() || !unknown.fences.is_empty() {
            return false;
        }
        drop(unknown);
        let Ok(registry) = self.surfaces.slots.try_lock() else { return false };
        let slots: Vec<_> = registry.values().cloned().collect();
        drop(registry);
        for slot in slots {
            let Ok(entry) = slot.entry.try_lock() else { return false };
            if !slot.notes.try_lock().is_ok_and(|notes| notes.is_empty()) {
                return false;
            }
            let Some(fns) = &self.presentation else { return false };
            if !entry.proofs.is_empty() || !entry.waiting.is_empty()
                || !entry.current.iter().chain(&entry.retired).all(|swapchain| {
                    may_end(swapchain.standing(), fns.retirement(), observed, entry.proven_present)
                })
            {
                return false;
            }
        }
        true
    }

    /// The client let go of surface `key`: its swapchains and the surface end once their work and presents did.
    pub(crate) fn release_surface(&self, key: u64) {
        if let Some(slot) = self.surfaces.slot(key) {
            slot.note(Note::Released, &self.surfaces);
        }
    }

    /// Look at the fences of acquires and presents without waiting, and destroy the swapchains and released surfaces
    /// whose work and presents are known to have ended. A surface whose lock is held now (an acquire, a present) is
    /// looked at next time; its lock is the only one held while its swapchains and the surface are destroyed.
    pub(crate) fn retire_presentation(&self) -> Vec<PresentEnd> {
        let Some(fns) = &self.presentation else {
            return Vec::new();
        };
        let view = self.view();
        // A lost device's fences may say anything; only a drained one says that nothing runs.
        let gone = view.lost && view.drained && view.recording == 0;
        let rule = fns.retirement();
        let mut ends = Vec::new();
        for (key, slot) in self.surfaces.all() {
            let Some(mut entry) = slot.try_lock(&self.surfaces) else {
                continue;
            };
            self.settle_proofs(&mut entry, view, gone);
            let proven = entry.proven_present;
            // A suspended swapchain is still current. Only the owner can acquire
            // it here, for proof with timeout zero, without returning a frame.
            if view.drained
                && !view.lost
                && rule == Retirement::SuccessorPresent
                && !entry.close_failed
                && !entry.lost
                && !entry.ended
                && entry.current.as_ref().is_some_and(|s| s.out == 0)
            {
                if let Err(fault) = self.prove_current(fns, &mut entry, true) {
                    entry.close_failed = true;
                    ends.push(PresentEnd::ProofFailed {
                        claim: entry.claim,
                        fault,
                    });
                }
            }
            let ready = |swapchain: &Swapchain| {
                (gone && swapchain.out == 0)
                    || (!view.lost && may_end(swapchain.standing(), rule, view.observed, proven))
            };
            if entry.released && entry.current.as_ref().is_some_and(ready) {
                if let Some(current) = entry.current.take() {
                    entry.retired.push(current);
                }
            }
            let mut kept = Vec::with_capacity(entry.retired.len());
            for swapchain in std::mem::take(&mut entry.retired) {
                if !ready(&swapchain) {
                    kept.push(swapchain);
                    continue;
                }
                let number = swapchain.number;
                // SAFETY: no frame of it is out, every submission that rendered into it was observed, its acquires and
                // presents are proven ended, or its device is lost and drained.
                unsafe { self.destroy_swapchain(fns, swapchain) };
                ends.push(PresentEnd::Swapchain {
                    claim: entry.claim,
                    swapchain: number,
                });
            }
            entry.retired = kept;
            let done = entry.released
                && !entry.ended
                && entry.current.is_none()
                && entry.retired.is_empty()
                && entry.proofs.is_empty()
                && entry.waiting.is_empty();
            if done {
                // SAFETY: none of its swapchains exists any more and none of its semaphores is pending.
                let target = unsafe { self.end_surface(fns, &mut entry) };
                ends.push(PresentEnd::Surface {
                    owned: entry.owned,
                    target,
                });
                drop(entry);
                self.surfaces.remove(key);
            }
        }
        ends
    }

    /// Settle the proofs whose fences signalled, and free the acquire semaphores whose waits were observed.
    fn settle_proofs(&self, entry: &mut SurfaceEntry, view: QueueView, gone: bool) {
        let mut kept = Vec::with_capacity(entry.proofs.len());
        for proof in std::mem::take(&mut entry.proofs) {
            // SAFETY: a fence of this device that lives until destroyed here; the query does not wait.
            let signalled = unsafe { self.device.get_fence_status(proof.fence) } == Ok(true);
            let ended = signalled && !view.lost;
            if !(ended || gone) {
                kept.push(proof);
                continue;
            }
            entry.settle(&proof, ended);
            // SAFETY: signalled, or its device is drained: the acquire or present it was given has ended.
            unsafe { self.device.destroy_fence(proof.fence, None) };
        }
        entry.proofs = kept;
        let free = &mut entry.free;
        entry.waiting.retain(|(semaphore, value)| {
            let ended = gone || (!view.lost && *value <= view.observed);
            if ended {
                free.push(*semaphore);
            }
            !ended
        });
    }

    /// Destroy the surface of `entry` and hand back its window's target, which the caller drops with no lock held.
    ///
    /// # Safety
    /// None of its swapchains exists, and none of its semaphores is pending.
    unsafe fn end_surface(
        &self,
        fns: &PresentFns,
        entry: &mut SurfaceEntry,
    ) -> Option<Box<dyn SurfaceTarget>> {
        // SAFETY: the caller's (VUID-vkDestroySurfaceKHR-surface-01266, VUID-vkDestroySemaphore-semaphore-05149).
        unsafe {
            for semaphore in std::mem::take(&mut entry.free) {
                self.device.destroy_semaphore(semaphore, None);
            }
            fns.surface.destroy_surface(entry.surface, None);
        }
        entry.ended = true;
        entry.target.take()
    }

    /// Everything of the presentation, at the destruction of the generation: swapchains before the device, surfaces
    /// before the instance. The windows' targets are returned, for the owner to drop with no lock held.
    ///
    /// # Safety
    /// `&mut self` at the destruction of the generation, with the evidence that nothing it took is still in use.
    pub(in crate::vulkan) unsafe fn destroy_presentation(&mut self) -> Targets {
        let slots = std::mem::take(
            self.surfaces
                .slots
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner),
        );
        let unknown = std::mem::take(
            self.surfaces
                .unknown
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner),
        );
        let mut targets = Targets::new();
        let Some(fns) = &self.presentation else {
            return targets;
        };
        // SAFETY: the caller proved queue and presentation settlement, or actual device loss and drain.
        unsafe {
            for slot in slots.into_values() {
                let mut entry = slot.lock(&self.surfaces);
                for proof in std::mem::take(&mut entry.proofs) {
                    self.device.destroy_fence(proof.fence, None);
                }
                let swapchains: Vec<Swapchain> = entry
                    .current
                    .take()
                    .into_iter()
                    .chain(std::mem::take(&mut entry.retired))
                    .collect();
                for swapchain in swapchains {
                    self.destroy_swapchain(fns, swapchain);
                }
                for (semaphore, _) in std::mem::take(&mut entry.waiting) {
                    self.device.destroy_semaphore(semaphore, None);
                }
                if !entry.ended {
                    targets.extend(self.end_surface(fns, &mut entry));
                }
            }
            for semaphore in unknown.semaphores {
                self.device.destroy_semaphore(semaphore, None);
            }
            for fence in unknown.fences {
                self.device.destroy_fence(fence, None);
            }
        }
        targets
    }

    /// Leave everything of the presentation alive with a device that is left alive, windows included.
    pub(in crate::vulkan) fn abandon_presentation(&mut self) {
        let slots = std::mem::take(
            self.surfaces
                .slots
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner),
        );
        std::mem::forget(slots);
    }
}
