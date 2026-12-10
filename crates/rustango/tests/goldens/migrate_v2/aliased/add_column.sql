-- postgres
[op 0] tx
  ALTER TABLE "acme_dw"."al_far" ADD COLUMN "m" INTEGER;
-- mysql
[op 0] autocommit
  ALTER TABLE `acme_dw`.`al_far` ADD COLUMN `m` INT;
-- sqlite
refused MV2-E035
