ALTER TABLE onboarding ADD COLUMN ranking_priorities TEXT NOT NULL DEFAULT '';
ALTER TABLE matches ADD COLUMN ranking_score REAL;
