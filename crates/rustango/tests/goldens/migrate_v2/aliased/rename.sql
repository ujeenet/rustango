-- postgres
[op 0] tx
  ALTER TABLE "acme_dw"."al_far" RENAME TO "al_far2";
  ALTER SEQUENCE "acme_dw"."al_far_id_seq" RENAME TO "al_far2_id_seq";
-- mysql
[op 0] autocommit
  ALTER TABLE `acme_dw`.`al_far` RENAME TO `acme_dw`.`al_far2`;
-- sqlite
refused MV2-E035
