//! Concept attachments: files kept beside a concept, versioned with the catalog.
//!
//! An attachment is a document of kind `attachment` at
//! `<concept stem>.files/<filename>` whose content is a JSON manifest
//! ([`manifest`]); its bytes live in a bucket ([`buckets`]). This module tree
//! grows one task at a time (plan `docs/superpowers/plans/2026-12-01-okf-mcp-attachments.md`);
//! Task 1 holds the types every later task shares; Task 4 adds the
//! [`store::AttachmentStore`] trait, its in-memory and filesystem backends.
//! Task 7 adds [`readiness`], the transition to "ready for attachments".

pub mod buckets;
pub mod credentials;
pub mod manifest;
pub mod readiness;
pub mod store;
pub mod token;
