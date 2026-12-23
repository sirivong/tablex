---
name: revenue-rules
description: >-
  How revenue is counted in the shop database. Use for revenue, sales and refund questions.
databases: [postgres, dynamodb]
---

Count only orders whose status is paid.
Refunds are rows with a negative total: subtract them.
