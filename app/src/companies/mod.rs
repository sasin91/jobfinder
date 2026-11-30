//! companies: the companies the user follows for openings (followed_companies). A company with a
//! career page or a LinkedIn company page is checked by the job scan at most once a day
//! (company_check), and the openings found there are the scan's posts, matched like any other. A
//! company with neither is a lead (a newly opened shop, a café with no website): only where it
//! is, who to talk to, notes, how it stands and a follow-up date are kept, and the day comes as a
//! notification.
//!
//! A company can also have an override score: the tag a match with it gets, wherever the post was
//! found (company_names compares the names), instead of the matcher's.
//!
//! The Companies screen calls company_service.

pub mod company_card;
pub mod company_check;
pub mod company_model;
pub mod company_names;
pub mod company_service;
