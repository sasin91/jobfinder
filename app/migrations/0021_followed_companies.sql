-- A company followed for openings (companies::company_model): its own career page and/or its
-- LinkedIn company page, which the scan checks at most once a day (company_check), or neither: a
-- lead, like a newly opened local café, of which only where it is, who to talk to, notes, how it
-- stands and a follow-up date are kept. Openings found are added to job_search_id's scanned posts
-- (NULL: the first active search) and matched like any scanned post.
--
-- status: following, contacted, applied or not_now. follow_up_on (yyyy-mm-dd) gives a
-- notification on that day. override_score, when set, is the tag (top, good, medium, poor) a match
-- with this company gets instead of the matcher's; top and good also get their résumé and
-- application written whatever the search's tailor_from_score. page_hash is sha1 of the career
-- page's text when last read, so the model is only asked about a page that changed (changed_at).
CREATE TABLE followed_companies (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  page_url TEXT NOT NULL DEFAULT '',
  linkedin_url TEXT NOT NULL DEFAULT '',
  address TEXT NOT NULL DEFAULT '',
  contact TEXT NOT NULL DEFAULT '',
  notes TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL DEFAULT 'following',
  follow_up_on TEXT DEFAULT NULL,
  override_score TEXT DEFAULT NULL,
  job_search_id INTEGER DEFAULT NULL REFERENCES job_searches (id) ON DELETE SET NULL,
  page_hash TEXT NOT NULL DEFAULT '',
  checked_at INTEGER DEFAULT NULL,
  changed_at INTEGER DEFAULT NULL,
  error TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
