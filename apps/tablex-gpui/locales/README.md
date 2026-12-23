# Interface texts

Every text of the app is a key of a `locales/*.yml` file, read with `t!("area.key")`. One file per area
(`grid.yml` is the data grid, `settings.yml` the Settings page, and so on). The format is rust-i18n format 2:

```yaml
_version: 2
grid:
  rows_other:
    en: "%{count} rows"
    vi: "%{count} dòng"
    zh-CN: "%{count} 行"
```

- `en` is the source and the fallback; `vi` is Vietnamese; `zh-CN` is Simplified Chinese (the code gpui-component
  uses for its own strings, so the component library and the app switch together).
- Every key has all three. The placeholders (`%{name}`) of a key are the same set in every language.
- Quote a text that holds `: `, starts with a symbol or ends with `:`.
- `locales/gpui_component.yml` only adds Vietnamese to the strings of the component library. gpui-component
  already has Simplified Chinese.
- `cargo nextest run -p tablex-gpui i18n` checks that every key has all languages with the same placeholders,
  that every key the source reads exists, and that no key goes unread.

Never translated: tablex (always lowercase), SQL, command and shell names, database and driver names
(PostgreSQL, MongoDB, Redis...), file formats (CSV, JSON, Parquet...), units (ms, MB, rows/s...), shortcuts and key
names (Cmd, Ctrl, Esc...), anything the database or a driver returned, and code in backticks.

## Glossary

One word for one idea, in every file. A new key follows this table; add a row when a new term comes up.

| English | Tiếng Việt | 简体中文 |
| --- | --- | --- |
| connection | kết nối | 连接 |
| database | cơ sở dữ liệu | 数据库 |
| schema | schema | 模式 |
| table | bảng | 表 |
| view | view | 视图 |
| collection | collection | 集合 |
| document | tài liệu | 文档 |
| key (Redis) | key | 键 |
| field | trường | 字段 |
| column | cột | 列 |
| row | dòng | 行 |
| index | chỉ mục | 索引 |
| primary key / foreign key | khoá chính / khoá ngoại | 主键 / 外键 |
| constraint | ràng buộc | 约束 |
| trigger | trigger | 触发器 |
| function / procedure | hàm / thủ tục | 函数 / 存储过程 |
| sequence | sequence | 序列 |
| query | truy vấn | 查询 |
| result | kết quả | 结果 |
| statement | câu lệnh | 语句 |
| script | script | 脚本 |
| transaction | giao dịch | 事务 |
| commit | commit | 提交 |
| rollback | rollback | 回滚 |
| session | phiên | 会话 |
| lock | khoá | 锁 |
| driver | driver | 驱动 |
| tunnel | tunnel | 隧道 |
| proxy | proxy | 代理 |
| agent | agent | 智能体 |
| assistant | trợ lý | 助手 |
| skill (of the assistant) | kỹ năng | 技能 |
| approval | duyệt | 审批 |
| tab / pane / sidebar | tab / ngăn / thanh bên | 标签页 / 窗格 / 侧边栏 |
| dialog | hộp thoại | 对话框 |
| settings | cài đặt | 设置 |
| theme | giao diện | 主题 |
| editor | trình soạn thảo | 编辑器 |
| grid | lưới | 网格 |
| filter / sort | lọc / sắp xếp | 筛选 / 排序 |
| import / export | nhập / xuất | 导入 / 导出 |
| backup / restore | sao lưu / khôi phục | 备份 / 恢复 |
| compare / sync | so sánh / đồng bộ | 对比 / 同步 |
| diagram | sơ đồ | 关系图 |
| dashboard | dashboard | 仪表盘 |
| replication / replica / standby | sao chép / replica / standby | 复制 / 副本 / 备用服务器 |
| replication lag | độ trễ | 延迟 |
| process list | danh sách tiến trình | 进程列表 |
| execution plan (Explain) | kế hoạch thực thi | 执行计划 |
| pipeline / stage (MongoDB) | pipeline / stage | 管道 / 阶段 |
| snippet | đoạn mã | 代码片段 |
| history | lịch sử | 历史记录 |
| read-only | chỉ đọc | 只读 |
| production | production | 生产 |
| master password | mật khẩu chính | 主密码 |
| save / cancel / apply | lưu / huỷ / áp dụng | 保存 / 取消 / 应用 |
| delete / remove | xoá / gỡ | 删除 / 移除 |
| copy / paste | sao chép / dán | 复制 / 粘贴 |
| refresh | làm mới | 刷新 |
| join (SQL) | join | 联接 |
| source / target (compare, transfer) | nguồn / đích | 源端 / 目标端 |
| AI provider | nhà cung cấp | 服务商 |
| ssh-agent (the program, not an AI agent) | ssh-agent | SSH Agent |

### Writing Simplified Chinese

- Natural and short, the tone of the native macOS and Windows apps; not word for word. Buttons and menu items are
  a verb (保存, 新建连接), not a sentence.
- Full-width punctuation (，。：；？！（）) in Chinese text; a Latin or numeric run (names, numbers, placeholders)
  has a space on each side where it meets Chinese characters, but not next to punctuation.
- No plural: the text for one and for many is the same, and the placeholder stays where the number goes.
- Traditional Chinese is not provided; a Traditional system language falls back to English.
