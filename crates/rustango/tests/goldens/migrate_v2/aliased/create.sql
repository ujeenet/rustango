-- postgres
[op 0] tx
  CREATE TABLE "acme_dw"."al_far" ("id" BIGSERIAL NOT NULL, "n" INTEGER, PRIMARY KEY ("id"), CONSTRAINT "al_far_n_pos" CHECK (n > 0));
  CREATE INDEX "al_far_n_idx" ON "acme_dw"."al_far" ("n");
-- mysql
[op 0] autocommit
  CREATE TABLE `acme_dw`.`al_far` (`id` BIGINT AUTO_INCREMENT NOT NULL, `n` INT, PRIMARY KEY (`id`), CONSTRAINT `al_far_n_pos` CHECK (n > 0), INDEX `al_far_n_idx` (`n`));
-- sqlite
refused MV2-E035
