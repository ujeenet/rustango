-- postgres
[op 0] tx
  ALTER TABLE "s3_t" ALTER COLUMN "status" DROP DEFAULT;
-- mysql
[op 0] autocommit
  ALTER TABLE `s3_t` ALTER COLUMN `status` DROP DEFAULT;
-- sqlite
[op 0] rebuild
  CREATE TABLE "_rustango_rebuild_s3_t" ("id" INTEGER NOT NULL, "status" TEXT NOT NULL, PRIMARY KEY ("id"));
  INSERT INTO "_rustango_rebuild_s3_t" ("id", "status") SELECT "id", "status" FROM "s3_t";
  DROP TABLE "s3_t";
  ALTER TABLE "_rustango_rebuild_s3_t" RENAME TO "s3_t";
