-- @engine:feature billing
CREATE VIEW invoice_summary AS
  SELECT org,
         date_trunc('month', issued_at) AS month,
         sum(total_cents)               AS total_cents,
         count(*)                       AS invoices
  FROM invoice
  GROUP BY 1, 2;
