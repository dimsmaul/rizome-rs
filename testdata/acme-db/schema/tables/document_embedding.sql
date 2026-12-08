-- @engine:feature ai
CREATE TABLE document_embedding (
  id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  account_id  bigint       NOT NULL,
  content     text         NOT NULL,
  embedding   vector(1536) NOT NULL,
  CONSTRAINT document_embedding_account_fk FOREIGN KEY (account_id) REFERENCES account (id)
);

-- @engine:feature ai
-- @engine:online
CREATE INDEX document_embedding_hnsw ON document_embedding
  USING hnsw (embedding vector_cosine_ops);
