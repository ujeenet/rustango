-- postgres
[op 0] autocommit
  CREATE INDEX CONCURRENTLY "al_far_id_n" ON "acme_dw"."al_far" ("id", "n");
[op 1] tx
  ALTER INDEX "acme_dw"."al_far_n_idx" RENAME TO "al_far_n_idx2";
[op 2] autocommit
  DROP INDEX CONCURRENTLY "acme_dw"."al_far_id_n";
-- mysql
[op 0] autocommit
  ALTER TABLE `acme_dw`.`al_far` ADD INDEX `al_far_id_n` (`id`, `n`), ALGORITHM=INPLACE, LOCK=NONE;
[op 1] autocommit
  ALTER TABLE `acme_dw`.`al_far` RENAME INDEX `al_far_n_idx` TO `al_far_n_idx2`;
[op 2] autocommit
  ALTER TABLE `acme_dw`.`al_far` DROP INDEX `al_far_id_n`;
-- sqlite
refused MV2-E035
