    Changes since drivers-v2026.12.19:
    - New drivers:
        - Elasticsearch 0.1.0: Added the Elasticsearch driver for Elasticsearch and OpenSearch (for tablex 0.1.24)
    - AI Assistant / MCP (tablex-mcp 0.1.19):
        - Added Elasticsearch and OpenSearch connections
        - Made a search request that deletes an index, or changes documents without a narrow query, a dangerous change
        - Made passwords and API keys in a console request hidden in the history and the audit log
        - Fixed a password being saved in plain text with a Cassandra URI that lists several hosts with ports
    - Databases:
        - Other drivers: Unchanged; install and update them in Driver Manager
