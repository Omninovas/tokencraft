ALTER TABLE users ADD COLUMN password_reset_generation bigint NOT NULL DEFAULT 0;

-- An absent binding identifies a link issued before this migration. Those links cannot be redeemed.
ALTER TABLE password_resets ADD COLUMN identity_generation bigint;

CREATE INDEX password_resets_bound_token_idx ON password_resets (token_hash)
WHERE identity_generation IS NOT NULL AND used_at IS NULL;

CREATE FUNCTION advance_password_reset_generation() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
  NEW.password_reset_generation := OLD.password_reset_generation + 1;
  RETURN NEW;
END;
$$;

CREATE TRIGGER users_advance_password_reset_generation
BEFORE UPDATE OF email, password_hash, password_version ON users
FOR EACH ROW
WHEN (OLD.email IS DISTINCT FROM NEW.email
   OR OLD.password_hash IS DISTINCT FROM NEW.password_hash
   OR OLD.password_version IS DISTINCT FROM NEW.password_version)
EXECUTE FUNCTION advance_password_reset_generation();
