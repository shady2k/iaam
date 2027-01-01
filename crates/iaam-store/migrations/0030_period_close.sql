-- Month-end period close per contour (`YYYY-MM`) and per-account confirmations
-- that no operations occurred for the remainder of the period (ALX-5813).

CREATE TABLE IF NOT EXISTS period_closes (
    owner           TEXT NOT NULL,
    contour         TEXT NOT NULL,
    contour_version INTEGER NOT NULL CHECK (contour_version >= 1),
    period          TEXT NOT NULL CHECK (length(period) = 7 AND substr(period, 5, 1) = '-'),
    closed_at       TEXT NOT NULL,
    note            TEXT,
    PRIMARY KEY (owner, contour, period),
    FOREIGN KEY (owner, contour, contour_version) REFERENCES contour_versions (owner, contour, version)
) STRICT;

CREATE TABLE IF NOT EXISTS period_no_activity_confirmations (
    owner       TEXT NOT NULL,
    contour     TEXT NOT NULL,
    account     TEXT NOT NULL,
    period      TEXT NOT NULL CHECK (length(period) = 7 AND substr(period, 5, 1) = '-'),
    recorded_at TEXT NOT NULL,
    note        TEXT,
    PRIMARY KEY (owner, contour, account, period),
    FOREIGN KEY (owner, account) REFERENCES accounts (owner, id)
) STRICT;

CREATE TRIGGER IF NOT EXISTS period_no_activity_confirmations_name_a_held_contour
BEFORE INSERT ON period_no_activity_confirmations
WHEN NOT EXISTS (
    SELECT 1 FROM contour_versions
    WHERE owner = NEW.owner AND contour = NEW.contour
)
BEGIN
    SELECT RAISE(ABORT, 'a no-activity confirmation must name a contour this owner holds');
END;

CREATE TRIGGER IF NOT EXISTS period_no_activity_confirmations_stay_on_a_held_contour
BEFORE UPDATE ON period_no_activity_confirmations
WHEN NOT EXISTS (
    SELECT 1 FROM contour_versions
    WHERE owner = NEW.owner AND contour = NEW.contour
)
BEGIN
    SELECT RAISE(ABORT, 'a no-activity confirmation must name a contour this owner holds');
END;
