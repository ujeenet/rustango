-- postgres
[op 0] tx
  ALTER TABLE "s3_t" ALTER COLUMN "amount" DROP DEFAULT;
  ALTER TABLE "s3_t" ALTER COLUMN "amount" TYPE NUMERIC(12, 3) USING "amount"::NUMERIC(12, 3);
-- mysql
[op 0] autocommit
  ALTER TABLE `s3_t` MODIFY COLUMN `amount` DECIMAL(12, 3);
-- sqlite
[op 0] rebuild
  CREATE TABLE "_rustango_rebuild_s3_t" ("id" INTEGER NOT NULL, "amount" NUMERIC(12, 3), PRIMARY KEY ("id"));
  INSERT INTO "_rustango_rebuild_s3_t" ("id", "amount") SELECT "id", "amount" FROM "s3_t";
  DROP TABLE "s3_t";
  ALTER TABLE "_rustango_rebuild_s3_t" RENAME TO "s3_t";
