-- postgres
[op 0] tx
  CREATE TABLE "acme_dw"."al_far" ("id" BIGSERIAL NOT NULL, "near_id" BIGINT, PRIMARY KEY ("id"), CONSTRAINT "al_fk_al_near" FOREIGN KEY ("near_id") REFERENCES "al_near" ("id"));
  CREATE INDEX "al_far_near_idx" ON "acme_dw"."al_far" ("near_id");
[op 1] tx
  ALTER TABLE "al_near" ADD COLUMN "far_id" BIGINT;
[op 2] autocommit
  CREATE INDEX CONCURRENTLY "al_near_far_idx" ON "al_near" ("far_id");
[op 3] tx
  ALTER TABLE "al_near" ADD CONSTRAINT "al_fk_al_far" FOREIGN KEY ("far_id") REFERENCES "acme_dw"."al_far" ("id") NOT VALID;
[op 3] autocommit
  ALTER TABLE "al_near" VALIDATE CONSTRAINT "al_fk_al_far";
-- mysql
[op 0] autocommit
  CREATE TABLE `acme_dw`.`al_far` (`id` BIGINT AUTO_INCREMENT NOT NULL, `near_id` BIGINT, PRIMARY KEY (`id`), CONSTRAINT `al_fk_al_near` FOREIGN KEY (`near_id`) REFERENCES `acme`.`al_near` (`id`), INDEX `al_far_near_idx` (`near_id`));
[op 1] autocommit
  ALTER TABLE `al_near` ADD COLUMN `far_id` BIGINT;
[op 2] autocommit
  ALTER TABLE `al_near` ADD INDEX `al_near_far_idx` (`far_id`), ALGORITHM=INPLACE, LOCK=NONE;
[op 3] autocommit
  ALTER TABLE `al_near` ADD CONSTRAINT `al_fk_al_far` FOREIGN KEY (`far_id`) REFERENCES `acme_dw`.`al_far` (`id`);
-- sqlite
refused MV2-E035
