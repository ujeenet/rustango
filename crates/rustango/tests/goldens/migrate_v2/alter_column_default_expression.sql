-- postgres
[op 0] tx
  ALTER TABLE "s3_t" ALTER COLUMN "seen_at" SET DEFAULT CURRENT_TIMESTAMP(6);
-- mysql
[op 0] autocommit
  ALTER TABLE `s3_t` MODIFY COLUMN `seen_at` DATETIME(6) DEFAULT CURRENT_TIMESTAMP(6) NOT NULL;
-- sqlite
[op 0] rebuild
  CREATE TABLE "_rustango_rebuild_s3_t" ("id" INTEGER NOT NULL, "seen_at" TEXT DEFAULT CURRENT_TIMESTAMP NOT NULL, PRIMARY KEY ("id"));
  INSERT INTO "_rustango_rebuild_s3_t" ("id", "seen_at") SELECT "id", "seen_at" FROM "s3_t";
  DROP TABLE "s3_t";
  ALTER TABLE "_rustango_rebuild_s3_t" RENAME TO "s3_t";
