-- postgres
[op 0] tx
  ALTER TABLE "al_near" SET SCHEMA "acme_dw";
[op 1] tx
  ALTER TABLE "acme_dw"."al_near" SET SCHEMA "acme";
-- mysql
[op 0] autocommit
  RENAME TABLE `al_near` TO `acme_dw`.`al_near`;
[op 1] autocommit
  RENAME TABLE `acme_dw`.`al_near` TO `al_near`;
-- sqlite
refused MV2-E035
