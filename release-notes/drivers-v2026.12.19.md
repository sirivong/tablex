    Changes since drivers-v2026.12.15:
    - New drivers:
        - Trino 0.1.0: Added the Trino driver (for tablex 0.1.23)
        - Cassandra 0.1.0: Added the Cassandra driver for Apache Cassandra and ScyllaDB (for tablex 0.1.23)
    - AI Assistant / MCP (tablex-mcp 0.1.18):
        - Added Trino, Cassandra and ScyllaDB connections
        - Made an EXPLAIN ANALYZE of a DELETE or UPDATE without WHERE a dangerous change
        - Made every CALL and every unknown table function on Trino, and every DELETE on Cassandra, a dangerous change
    - Databases:
        - Other drivers: Unchanged; install and update them in Driver Manager
