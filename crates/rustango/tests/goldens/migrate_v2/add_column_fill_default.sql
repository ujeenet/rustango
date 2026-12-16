-- postgres
[op 0] tx
  ALTER TABLE "s3_parent" ADD COLUMN "motto" VARCHAR(20) DEFAULT 'it''s' NOT NULL;
[op 1] tx
  ALTER TABLE "s3_parent" ADD COLUMN "active" BOOLEAN DEFAULT true NOT NULL;
[op 2] tx
  ALTER TABLE "s3_parent" ADD COLUMN "since" DATE DEFAULT '2024-02-29' NOT NULL;
[op 3] tx
  ALTER TABLE "s3_parent" ALTER COLUMN "motto" DROP DEFAULT;
[op 4] tx
  ALTER TABLE "s3_parent" ALTER COLUMN "active" DROP DEFAULT;
[op 5] tx
  ALTER TABLE "s3_parent" ALTER COLUMN "since" DROP DEFAULT;
-- mysql
[op 0] autocommit
  ALTER TABLE `s3_parent` ADD COLUMN `motto` VARCHAR(20) DEFAULT 'it''s' NOT NULL;
[op 1] autocommit
  ALTER TABLE `s3_parent` ADD COLUMN `active` TINYINT(1) DEFAULT true NOT NULL;
[op 2] autocommit
  ALTER TABLE `s3_parent` ADD COLUMN `since` DATE DEFAULT '2024-02-29' NOT NULL;
[op 3] autocommit
  ALTER TABLE `s3_parent` ALTER COLUMN `motto` DROP DEFAULT;
[op 4] autocommit
  ALTER TABLE `s3_parent` ALTER COLUMN `active` DROP DEFAULT;
[op 5] autocommit
  ALTER TABLE `s3_parent` ALTER COLUMN `since` DROP DEFAULT;
-- sqlite
[op 0] tx
  ALTER TABLE "s3_parent" ADD COLUMN "motto" TEXT DEFAULT 'it''s' NOT NULL;
[op 1] tx
  ALTER TABLE "s3_parent" ADD COLUMN "active" INTEGER DEFAULT true NOT NULL;
[op 2] tx
  ALTER TABLE "s3_parent" ADD COLUMN "since" TEXT DEFAULT '2024-02-29' NOT NULL;
[op 3] rebuild
  CREATE TABLE "_rustango_rebuild_s3_parent" ("id" INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, "name" TEXT, "motto" TEXT NOT NULL, "active" INTEGER DEFAULT true NOT NULL, "since" TEXT DEFAULT '2024-02-29' NOT NULL);
  INSERT INTO "_rustango_rebuild_s3_parent" ("id", "name", "motto", "active", "since") SELECT "id", "name", "motto", "active", "since" FROM "s3_parent";
  DELETE FROM sqlite_sequence WHERE name = '_rustango_rebuild_s3_parent';
  INSERT INTO sqlite_sequence (name, seq) SELECT '_rustango_rebuild_s3_parent', seq FROM sqlite_sequence WHERE name = 's3_parent';
  DROP TABLE "s3_parent";
  ALTER TABLE "_rustango_rebuild_s3_parent" RENAME TO "s3_parent";
[op 4] rebuild
  CREATE TABLE "_rustango_rebuild_s3_parent" ("id" INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, "name" TEXT, "motto" TEXT NOT NULL, "active" INTEGER NOT NULL, "since" TEXT DEFAULT '2024-02-29' NOT NULL);
  INSERT INTO "_rustango_rebuild_s3_parent" ("id", "name", "motto", "active", "since") SELECT "id", "name", "motto", "active", "since" FROM "s3_parent";
  DELETE FROM sqlite_sequence WHERE name = '_rustango_rebuild_s3_parent';
  INSERT INTO sqlite_sequence (name, seq) SELECT '_rustango_rebuild_s3_parent', seq FROM sqlite_sequence WHERE name = 's3_parent';
  DROP TABLE "s3_parent";
  ALTER TABLE "_rustango_rebuild_s3_parent" RENAME TO "s3_parent";
[op 5] rebuild
  CREATE TABLE "_rustango_rebuild_s3_parent" ("id" INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, "name" TEXT, "motto" TEXT NOT NULL, "active" INTEGER NOT NULL, "since" TEXT NOT NULL);
  INSERT INTO "_rustango_rebuild_s3_parent" ("id", "name", "motto", "active", "since") SELECT "id", "name", "motto", "active", "since" FROM "s3_parent";
  DELETE FROM sqlite_sequence WHERE name = '_rustango_rebuild_s3_parent';
  INSERT INTO sqlite_sequence (name, seq) SELECT '_rustango_rebuild_s3_parent', seq FROM sqlite_sequence WHERE name = 's3_parent';
  DROP TABLE "s3_parent";
  ALTER TABLE "_rustango_rebuild_s3_parent" RENAME TO "s3_parent";
