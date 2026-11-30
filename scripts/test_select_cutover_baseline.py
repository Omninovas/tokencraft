"""Exercise cutover baseline selection with disposable Git history."""

from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from select_cutover_baseline import git, select


class CutoverBaselineTest(unittest.TestCase):
    def setUp(self):
        directory = self.enterContext(TemporaryDirectory())
        self.repo = Path(directory) / "repository"
        self.repo.mkdir()
        git(self.repo, "init", "--initial-branch=main", "--quiet")
        git(self.repo, "config", "user.name", "Cutover fixture")
        git(self.repo, "config", "user.email", "cutover@example.test")

    def commit(self, title, *, migrations=()):
        folder = self.repo / "crates/db/migrations"
        folder.mkdir(parents=True, exist_ok=True)
        for schema, oldest in migrations:
            statement = (
                "INSERT INTO public.gateway_schema_compatibility\n"
                "  (migration_version, oldest_gateway_schema)\n"
                f"VALUES ({schema}, {oldest});\n"
                if oldest is not None else "SELECT 1;\n"
            )
            (folder / f"{schema:04d}_fixture.sql").write_text(statement, encoding="utf-8")
        (self.repo / "README.md").write_text(title + "\n", encoding="utf-8")
        git(self.repo, "add", "--", "README.md", "crates/db/migrations")
        git(self.repo, "commit", "--quiet", "-m", title)
        return git(self.repo, "rev-parse", "HEAD")

    def test_uses_the_latest_prior_source_when_two_migrations_land_together(self):
        self.commit("Install schema 111", migrations=((111, None),))
        baseline = self.commit("Fix worker behavior on schema 111")
        self.commit("Install schemas 112 and 113", migrations=((112, 111), (113, 111)))
        self.commit("Update documentation")
        self.assertEqual(select(self.repo), (baseline, 111, True))

    def test_a_merge_uses_the_published_first_parent(self):
        baseline = self.commit("Install schema 111", migrations=((111, None),))
        git(self.repo, "switch", "--quiet", "-c", "feature")
        self.commit("First migration on the topic branch", migrations=((112, 111),))
        self.commit("Second migration on the topic branch", migrations=((113, 111),))
        git(self.repo, "switch", "--quiet", "main")
        git(self.repo, "merge", "--quiet", "--no-ff", "feature", "-m", "Merge migrations")
        self.assertEqual(select(self.repo), (baseline, 111, True))

    def test_an_integration_merge_uses_the_parent_with_the_published_ledger(self):
        self.commit("Install schema 111", migrations=((111, None),))
        git(self.repo, "branch", "published")
        self.commit("Stage unpublished schema 112", migrations=((112, None),))
        git(self.repo, "switch", "--quiet", "published")
        self.commit("Publish schema 112", migrations=((112, 111),))
        git(self.repo, "mv", "crates/db/migrations/0112_fixture.sql", "crates/db/migrations/0112_release.sql")
        baseline = self.commit("Record the published migration name")
        git(self.repo, "switch", "--quiet", "main")
        git(self.repo, "merge", "--quiet", "--no-ff", "--no-commit", "-X", "ours", "published")
        git(self.repo, "mv", "crates/db/migrations/0112_fixture.sql", "crates/db/migrations/0113_fixture.sql")
        git(self.repo, "commit", "--quiet", "-m", "Keep the published ledger and shift unpublished schema")
        self.assertEqual(select(self.repo), (baseline, 112, False))

    def test_an_edited_prior_migration_is_not_a_compatible_prefix(self):
        self.commit("Install schema 111", migrations=((111, None),))
        self.commit("Edit schema 111 and add schema 112", migrations=((111, 111), (112, 111)))
        with self.assertRaisesRegex(ValueError, "byte-identical prefix"):
            select(self.repo)

    def test_a_migration_cannot_be_inserted_behind_the_baseline(self):
        self.commit("Install schemas 111 and 113", migrations=((111, None), (113, 111)))
        self.commit("Backfill schema 112 while adding 114", migrations=((112, 111), (114, 113)))
        with self.assertRaisesRegex(ValueError, "byte-identical prefix"):
            select(self.repo)

    def test_a_pending_migration_can_require_the_prior_processes_to_stop(self):
        baseline = self.commit("Install schema 111", migrations=((111, None),))
        self.commit("Install a breaking change", migrations=((112, 112), (113, 111)))
        self.assertEqual(select(self.repo), (baseline, 111, False))

    def test_a_missing_compatibility_declaration_requires_the_prior_processes_to_stop(self):
        baseline = self.commit("Install schema 111", migrations=((111, None),))
        self.commit("Add an undeclared schema change", migrations=((112, None),))
        self.assertEqual(select(self.repo), (baseline, 111, False))

    def test_a_shallow_checkout_fetches_the_missing_first_parent_when_requested(self):
        baseline = self.commit("Install schema 111", migrations=((111, None),))
        self.commit("Add a compatible migration", migrations=((112, 111),))
        self.commit("Update documentation")
        git(self.repo, "config", "uploadpack.allowFilter", "true")
        clone = self.repo.parent / "shallow"
        git(self.repo, "clone", "--quiet", "--depth=1", "--filter=blob:none", self.repo.as_uri(), str(clone))
        with self.assertRaisesRegex(ValueError, "first parent"):
            select(clone)
        self.assertEqual(select(clone, deepen=True), (baseline, 111, True))


if __name__ == "__main__":
    unittest.main()
