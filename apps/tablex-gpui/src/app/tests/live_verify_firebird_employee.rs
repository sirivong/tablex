// Live verification of the Firebird integration of the app against Firebird's own example database, `employee.fdb` (see
// `rust-engine/crates/dbengine-firebird/tests/live_employee.rs` for where to find it and how to put it on a server):
//
//   TABLEX_TEST_FIREBIRD_EMPLOYEE_URI='firebird://SYSDBA:<password>@HOST:PORT//var/lib/firebird/data/employee.fdb'
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 live_verify_firebird_employee
//
// The tests change nothing in the example for good: what they write is written back, or goes to a table of their own that is dropped.

/// The tables of the example and the rows in each.
const EMPLOYEE_TABLES: [(&str, usize); 10] = [
    ("COUNTRY", 26),
    ("CUSTOMER", 15),
    ("DEPARTMENT", 22),
    ("EMPLOYEE", 104),
    ("EMPLOYEE_PROJECT", 92),
    ("JOB", 52),
    ("PROJECT", 16),
    ("PROJ_DEPT_BUDGET", 24),
    ("SALARY_HISTORY", 49),
    ("SALES", 33),
];

fn employee_sorted(names: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
    names.sort();
    names
}

fn employee_sorted_labels(mut labels: Vec<String>) -> Vec<String> {
    labels.sort();
    labels
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_EMPLOYEE_URI (the example database of Firebird, SYSDBA)"]
fn live_verify_firebird_employee_every_group_node_ddl_and_table_of_the_example_loads(cx: &mut TestAppContext) {
    use crate::navigator::TableFolder;
    let Some(uri) = vc_uri("TABLEX_TEST_FIREBIRD_EMPLOYEE_URI") else { return };
    let database = fb_label(&uri);
    let mut rig = nav_rig(cx, ConnectionKind::Firebird, FIREBIRD_DRIVER, &uri);
    let key = rig.key.clone();
    // A tall window: the sidebar draws the rows in view only, and a table with its folders open is a long list.
    rig.visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(2600.0)));
    settle(rig.visual);
    rig.expand(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    rig.expand(&schema_node(&key, &database, ""));
    let group = |group| group_node(&key, &database, "", group);

    // 1. Every group lists what the example has, and nothing of the system.
    let procedures = ["ADD_EMP_PROJ", "ALL_LANGS", "DELETE_EMPLOYEE", "DEPT_BUDGET", "GET_EMP_PROJ", "MAIL_LABEL", "ORG_CHART", "SHIP_ORDER", "SHOW_LANGS", "SUB_TOT_BUDGET"];
    let triggers = ["POST_NEW_ORDER", "SAVE_SALARY_CHANGE", "SET_CUST_NO", "SET_EMP_NO"];
    let domains = [
        "ADDRESSLINE", "BUDGET", "COUNTRYNAME", "CUSTNO", "DEPTNO", "EMPNO", "FIRSTNAME", "JOBCODE", "JOBGRADE", "LASTNAME", "PHONENUMBER", "PONUMBER", "PRODTYPE", "PROJNO",
        "SALARY",
    ];
    let exceptions = ["CUSTOMER_CHECK", "CUSTOMER_ON_HOLD", "ORDER_ALREADY_SHIPPED", "REASSIGN_SALES", "UNKNOWN_EMP_ID"];
    let tables: Vec<&str> = EMPLOYEE_TABLES.iter().map(|(name, _)| *name).collect();
    for (target, expected) in [
        (ObjectGroup::Tables, employee_sorted(&tables)),
        (ObjectGroup::Views, employee_sorted(&["PHONE_LIST"])),
        (ObjectGroup::Procedures, employee_sorted(&procedures)),
        (ObjectGroup::Sequences, employee_sorted(&["CUST_NO_GEN", "EMP_NO_GEN"])),
        (ObjectGroup::Triggers, employee_sorted(&triggers)),
        (ObjectGroup::Domains, employee_sorted(&domains)),
        (ObjectGroup::Exceptions, employee_sorted(&exceptions)),
    ] {
        rig.expand(&group(target));
        assert_eq!(employee_sorted_labels(rig.tree_children(&group(target))), expected, "{target:?}");
        rig.click_node(&group(target), "nav-disclosure");
    }
    // The groups the example has nothing in say so, without an error.
    for target in [ObjectGroup::Functions, ObjectGroup::Packages] {
        rig.click_node(&group(target), "nav-disclosure");
        settle(rig.visual);
        assert!(rig.tree_children(&group(target)).is_empty(), "{target:?}");
        rig.click_node(&group(target), "nav-disclosure");
    }
    let system = group(ObjectGroup::SystemTables);
    rig.expand(&system);
    let system_tables = rig.tree_children(&system);
    assert!(system_tables.len() > 40 && system_tables.iter().any(|name| name == "MON$STATEMENTS"), "{system_tables:?}");
    rig.click_node(&system, "nav-disclosure");

    // 2. Every table and the view opens its folders: the columns as the catalog counts them, the keys, the indexes, the triggers.
    rig.expand(&group(ObjectGroup::Tables));
    rig.expand(&group(ObjectGroup::Views));
    let node = |name: &str| object_node(&key, &database, "", name);
    for (table, _) in EMPLOYEE_TABLES {
        rig.expand(&node(table));
        let folder = |target| node(table).table_folder(target).expect("a table");
        assert_eq!(rig.tree_children(&node(table)), ["Columns", "Indexes", "Constraints", "Foreign Keys", "Triggers"], "{table}");
        let counted: usize = dt_select(&rig.session, &format!("SELECT COUNT(*) FROM RDB$RELATION_FIELDS WHERE RDB$RELATION_NAME = '{table}'")).parse().unwrap();
        for (target, wanted) in [
            (TableFolder::Columns, Some(counted)),
            (TableFolder::Constraints, None),
            (TableFolder::Indexes, None),
            (TableFolder::ForeignKeys, None),
            (TableFolder::Triggers, None),
        ] {
            rig.expand(&folder(target));
            let children = rig.tree_children(&folder(target));
            if let Some(wanted) = wanted {
                assert_eq!(children.len(), wanted, "{table} {target:?}: {children:?}");
            }
            if matches!(target, TableFolder::Constraints) {
                assert!(!children.is_empty(), "{table} has a primary key: {children:?}");
            }
        }
        // The columns of the tables the example made with domains, arrays and computed columns.
        if table == "JOB" {
            let columns = rig.tree_children(&folder(TableFolder::Columns));
            assert!(columns.iter().any(|name| name == "LANGUAGE_REQ"), "{columns:?}");
        }
        if table == "EMPLOYEE" {
            let triggers = rig.tree_children(&folder(TableFolder::Triggers));
            assert_eq!(employee_sorted_labels(triggers), employee_sorted(&["SAVE_SALARY_CHANGE", "SET_EMP_NO"]));
            let foreign = rig.tree_children(&folder(TableFolder::ForeignKeys));
            assert_eq!(foreign.len(), 2, "{foreign:?}");
        }
        rig.click_node(&node(table), "nav-disclosure");
    }
    rig.expand(&node("PHONE_LIST"));
    assert_eq!(rig.tree_children(&node("PHONE_LIST")), ["Columns"]);
    rig.click_node(&node("PHONE_LIST"), "nav-disclosure");
    assert!(rig.navigator_errors().iter().all(Option::is_none), "no node failed to load: {:?}", rig.navigator_errors());
    for target in [ObjectGroup::Tables, ObjectGroup::Views] {
        rig.click_node(&group(target), "nav-disclosure");
    }

    // 3. The source of every routine, trigger, sequence, domain and exception opens in a tab, and of every table and the view from the driver.
    for (target, names, needle) in [
        (ObjectGroup::Procedures, procedures.to_vec(), "CREATE OR ALTER PROCEDURE"),
        (ObjectGroup::Triggers, triggers.to_vec(), "CREATE OR ALTER TRIGGER"),
        (ObjectGroup::Sequences, vec!["CUST_NO_GEN", "EMP_NO_GEN"], "CREATE SEQUENCE"),
        (ObjectGroup::Domains, domains.to_vec(), "CREATE DOMAIN"),
        (ObjectGroup::Exceptions, exceptions.to_vec(), "CREATE EXCEPTION"),
    ] {
        rig.expand(&group(target));
        for name in names {
            let id = rig.schema_object(&group(target), name);
            rig.double_click_node(&id);
            let text = rig.source();
            assert!(text.contains(needle) && text.contains(name), "{target:?} {name}: {text}");
        }
        rig.click_node(&group(target), "nav-disclosure");
    }
    let describe = |name: &str| -> serde_json::Value {
        rig.session.lock().unwrap().describe_object(&serde_json::json!({ "database": database, "object": name })).unwrap_or_else(|error| panic!("{name}: {error}"))
    };
    for (table, _) in EMPLOYEE_TABLES.iter().copied().chain([("PHONE_LIST", 104)]) {
        let described = describe(table);
        let ddl = described["ddl"].as_str().unwrap_or_default();
        assert!(ddl.starts_with(&format!("CREATE {} \"{table}\"", if table == "PHONE_LIST" { "VIEW" } else { "TABLE" })), "{table}: {ddl}");
    }
    let job = describe("JOB");
    assert!(job["ddl"].as_str().unwrap().contains("\"LANGUAGE_REQ\" VARCHAR(15)[1:5] CHARACTER SET NONE"), "{job}");
    assert!(describe("EMPLOYEE")["ddl"].as_str().unwrap().contains("\"FULL_NAME\" COMPUTED BY (last_name || ', ' || first_name)"));

    // 4. Every table and the view opens as the table tab does: the first page, the rows the catalog counts, no error.
    // (The tabs of the sources were opened and active: the table tab is the first one.)
    let tab = rig.tab;
    rig.activate(tab);
    rig.set_page_size(1000);
    for (table, count) in EMPLOYEE_TABLES.iter().copied().chain([("PHONE_LIST", 104)]) {
        rig.open_table_in(&database, None, table);
        rig.wait_structure();
        assert_eq!(rig.rows(), count, "{table}");
        assert_eq!(rig.paging(), (0, false), "{table}");
        assert!(rig.log().is_empty(), "{table}: {:?}", rig.log_text());
    }
    // The array and the blobs of the example in the grid: a marker for the array, the text of the blob.
    rig.open_table_in(&database, None, "JOB");
    rig.wait_structure();
    let cells = rig.grid_rows();
    assert!(cells.iter().any(|row| row.iter().any(|cell| cell == "[ARRAY]")), "an array shows as a marker");
    rig.open_table_in(&database, None, "PROJECT");
    rig.wait_structure();
    let cells = rig.grid_rows();
    assert!(cells.iter().any(|row| row.iter().any(|cell| cell.starts_with("Design a video data base management system"))), "the text blob shows its text");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_EMPLOYEE_URI (the example database of Firebird, SYSDBA)"]
fn live_verify_firebird_employee_runs_the_procedures_explains_joins_and_completes_tables_and_columns(cx: &mut TestAppContext) {
    use engine_plan::ExplainDialect;
    let Some(uri) = vc_uri("TABLEX_TEST_FIREBIRD_EMPLOYEE_URI") else { return };
    let database = fb_label(&uri);
    let mut rig = nav_rig(cx, ConnectionKind::Firebird, FIREBIRD_DRIVER, &uri);
    let key = rig.key.clone();
    let (app, tab) = (rig.app.clone(), rig.tab);
    rig.set_page_size(1000);

    // 1. The selectable procedures, with the arguments the example is made for: the rows and the first cell.
    for (sql, rows, first) in [
        ("SELECT * FROM DEPT_BUDGET('100')", 1, "7900000.00"),
        ("SELECT * FROM SUB_TOT_BUDGET('100')", 1, "3800000.00"),
        ("SELECT * FROM ORG_CHART", 22, "NULL"),
        ("SELECT * FROM GET_EMP_PROJ(4)", 2, "VBASE"),
        ("SELECT * FROM MAIL_LABEL(1001)", 1, "Signature Design"),
        ("SELECT * FROM SHOW_LANGS('SRep', 4, 'England')", 5, "English"),
        ("EXECUTE PROCEDURE DEPT_BUDGET '100'", 1, "7900000.00"),
    ] {
        run_confirmed(&mut rig, sql);
        vl_ok(&mut rig, sql);
        assert_eq!(rig.rows(), rows, "{sql}");
        assert_eq!(rig.grid_rows()[0][0].trim(), first, "{sql}");
    }
    run_confirmed(&mut rig, "SELECT * FROM ALL_LANGS");
    vl_ok(&mut rig, "ALL_LANGS");
    assert_eq!(rig.rows().to_string(), oa_scalar(&mut rig, "SELECT COUNT(*) FROM ALL_LANGS"));
    // 2. The ones that do something, inside a transaction that is rolled back: what they did is seen, and then it is gone.
    let pair = oa_scalar(
        &mut rig,
        "SELECT FIRST 1 e.EMP_NO || ' ' || p.PROJ_ID FROM EMPLOYEE e, PROJECT p WHERE NOT EXISTS (SELECT 1 FROM EMPLOYEE_PROJECT x WHERE x.EMP_NO = e.EMP_NO AND x.PROJ_ID = p.PROJ_ID) ORDER BY e.EMP_NO, p.PROJ_ID",
    );
    let (employee, project) = pair.split_once(' ').expect("an employee and a project");
    let before = (oa_scalar(&mut rig, "SELECT COUNT(*) FROM EMPLOYEE_PROJECT"), oa_scalar(&mut rig, "SELECT COUNT(*) FROM EMPLOYEE"));
    run_confirmed(
        &mut rig,
        &format!(
            "SET TRANSACTION;\nEXECUTE PROCEDURE ADD_EMP_PROJ({employee}, '{project}');\nEXECUTE PROCEDURE DELETE_EMPLOYEE(2);\n\
             SELECT (SELECT COUNT(*) FROM EMPLOYEE_PROJECT) AS PROJECTS, (SELECT COUNT(*) FROM EMPLOYEE) AS EMPLOYEES FROM RDB$DATABASE;\nROLLBACK;"
        ),
    );
    vl_ok(&mut rig, "the procedures that write");
    let inside = rig.grid_rows();
    assert_eq!(inside[0][1], (before.1.parse::<usize>().unwrap() - 1).to_string(), "the employee is gone inside the transaction: {inside:?}");
    assert_eq!((oa_scalar(&mut rig, "SELECT COUNT(*) FROM EMPLOYEE_PROJECT"), oa_scalar(&mut rig, "SELECT COUNT(*) FROM EMPLOYEE")), before, "rolled back");
    // One the example refuses: the exception of the example, in the server's words, and the session goes on.
    for (sql, said) in [
        ("EXECUTE PROCEDURE DELETE_EMPLOYEE(11)", "Reassign the sales records before deleting this employee."),
        ("EXECUTE PROCEDURE SHIP_ORDER('V91E0210')", "Order status is \"shipped.\""),
        ("EXECUTE PROCEDURE SHIP_ORDER('V9336100')", "This customer is on hold."),
    ] {
        rig.run(sql);
        rig.wait_not_running_or_confirm();
        match rig.status() {
            crate::query::QueryStatus::Failed(message) => assert!(message.contains(said), "{sql}: {message}"),
            other => panic!("{sql} did not fail: {other:?}"),
        }
    }
    assert_eq!(oa_scalar(&mut rig, "SELECT COUNT(*) FROM EMPLOYEE"), before.1);

    // 3. Explain of joins, a view and a procedure: the tree of the server's plan, and the statement was not run.
    let logged = rig.log().len();
    assert_eq!(logged, 3, "the three refusals are in the error log: {:?}", rig.log_text());
    app.update(rig.visual, |this, cx| {
        this.workspace.activate_tab(tab);
        cx.notify();
    });
    settle(rig.visual);
    for (sql, tables) in [
        ("SELECT e.FULL_NAME, d.DEPARTMENT FROM EMPLOYEE e JOIN DEPARTMENT d ON d.DEPT_NO = e.DEPT_NO WHERE e.EMP_NO = 2", vec!["EMPLOYEE", "DEPARTMENT"]),
        (
            "SELECT c.CUSTOMER, e.LAST_NAME, s.TOTAL_VALUE FROM SALES s JOIN CUSTOMER c ON c.CUST_NO = s.CUST_NO JOIN EMPLOYEE e ON e.EMP_NO = s.SALES_REP WHERE s.ORDER_STATUS = 'open' ORDER BY s.TOTAL_VALUE DESC",
            vec!["SALES", "CUSTOMER", "EMPLOYEE"],
        ),
        ("SELECT * FROM PHONE_LIST WHERE EMP_NO = 5", vec!["EMPLOYEE", "DEPARTMENT"]),
        ("SELECT * FROM DEPT_BUDGET('100')", vec!["DEPT_BUDGET"]),
    ] {
        rig.set_sql(sql);
        assert!(rig.rendered("explain-query"));
        rig.click("explain-query");
        rig.wait_not_running("the explain run");
        let nodes = rig.plan_nodes().unwrap_or_else(|| panic!("{sql}: a plan; status {:?}, log {:?}", rig.status(), rig.log_text()));
        assert!(nodes >= 2, "{sql}: {nodes}");
        app.read_with(rig.visual, |this, _| {
            let view = this.workspace.runtime(tab).unwrap().plan.as_ref().unwrap();
            assert_eq!(view.dialect, ExplainDialect::Firebird);
            assert_eq!(view.plan.nodes[0].operation, "Select Expression");
            assert!(view.plan.warnings.is_empty(), "{sql}: {:?}", view.plan.warnings);
            let named: Vec<&str> = view.plan.nodes.iter().filter_map(|node| node.object.as_deref()).collect();
            for table in &tables {
                assert!(named.iter().any(|name| name.contains(table)), "{table} in {named:?} for {sql}");
            }
        });
    }
    assert_eq!(rig.log().len(), logged, "the plans logged nothing: {:?}", rig.log_text());

    // 4. Completion: the tables of the example and the columns behind an alias, computed and array columns among them.
    rig.expand(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    rig.expand(&schema_node(&key, &database, ""));
    rig.expand(&group_node(&key, &database, "", ObjectGroup::Tables));
    rig.expand(&group_node(&key, &database, "", ObjectGroup::Views));
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.tab_mut(tab).unwrap().database = database.clone();
        cx.notify();
    });
    rig.activate(tab);
    for (typed, what, wanted) in [
        ("select * from EMPLOYEE_P", "a table", "EMPLOYEE_PROJECT"),
        ("select * from PHONE_", "a view", "PHONE_LIST"),
        ("select * from EMPLOYEE e where e.FULL_", "a computed column of the alias", "FULL_NAME"),
        ("select * from JOB j where j.LANGUAGE_", "an array column of the alias", "LANGUAGE_REQ"),
        ("select * from SALES s join CUSTOMER c on c.CUST_NO = s.CUST_N", "a column of the other table", "CUST_NO"),
    ] {
        type_in_editor(rig.visual, typed);
        fb_menu_with(&mut rig, what, wanted);
        rig.visual.simulate_keystrokes("escape");
    }
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_EMPLOYEE_URI (the example database of Firebird, SYSDBA)"]
fn live_verify_firebird_employee_edits_a_row_in_the_grid_and_shows_what_a_trigger_refuses(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_FIREBIRD_EMPLOYEE_URI") else { return };
    let database = fb_label(&uri);
    let s = vc_name("cf_vf").to_uppercase();
    let mut rig = nav_rig(cx, ConnectionKind::Firebird, FIREBIRD_DRIVER, &uri);
    // The example is written back even when the test fails half way.
    let _cleanup = FirebirdCleanup(rig.session.clone(), vec![format!("DROP TABLE {s}_T"), "UPDATE DEPARTMENT SET LOCATION = 'Monterey' WHERE DEPT_NO = '000'".to_owned()]);
    rig.set_page_size(1000);
    // A table of its own, with triggers that refuse (made first: a table tab runs no statement of its own).
    run_confirmed(&mut rig, &format!("CREATE TABLE {s}_T (ID INTEGER NOT NULL PRIMARY KEY, V VARCHAR(20))"));
    vl_ok(&mut rig, "the table");
    run_confirmed(
        &mut rig,
        &format!(
            "CREATE TRIGGER {s}_T_BIU FOR {s}_T ACTIVE BEFORE INSERT OR UPDATE POSITION 0 AS BEGIN \
             IF (NEW.V = 'bad') THEN EXCEPTION REASSIGN_SALES; IF (NEW.V = 'held') THEN EXCEPTION CUSTOMER_ON_HOLD 'the trigger refuses ' || NEW.ID; END"
        ),
    );
    vl_ok(&mut rig, "the trigger");
    run_confirmed(&mut rig, &format!("INSERT INTO {s}_T VALUES (1, 'fine')"));
    vl_ok(&mut rig, "the row");

    // 1. A cell of the example's own table, edited through the inline editor and applied (a key of one column, a CHAR(3) one); then written
    // back, so the example is as it was.
    rig.open_table_in(&database, None, "DEPARTMENT");
    rig.wait_structure();
    rig.rerun_table("DEPT_NO = '000'", "");
    assert_eq!(rig.rows(), 1);
    let before = rig.grid_rows()[0].clone();
    assert_eq!(before[5], "Monterey", "{before:?}");
    rig.edit_cell(0, 5, "Moon \u{e9}\u{20ac}");
    assert_eq!(rig.staged(), (1, 0));
    let request = rig.batch_request();
    assert_eq!(request.object.as_deref(), Some("DEPARTMENT"));
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.detail_error(), None);
    assert_eq!(dt_select(&rig.session, "SELECT LOCATION FROM DEPARTMENT WHERE DEPT_NO = '000'"), "Moon \u{e9}\u{20ac}");
    rig.rerun_table("DEPT_NO = '000'", "");
    rig.edit_cell(0, 5, &before[5]);
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(rig.detail_error(), None);
    assert_eq!(dt_select(&rig.session, "SELECT LOCATION FROM DEPARTMENT WHERE DEPT_NO = '000'"), before[5]);
    assert!(rig.log().is_empty(), "{:?}", rig.log_text());

    // 2. The table whose triggers refuse: the Apply fails with the exception's message, nothing of it is kept, and what was staged stays staged.
    rig.rerun_table("", "");
    rig.open_table_in(&database, None, &format!("{s}_T"));
    rig.wait_structure();
    rig.rerun_table("", "ID");
    rig.edit_cell(0, 1, "bad");
    rig.apply();
    rig.wait_apply_finished_or_error();
    let log = rig.log_text().join("\n");
    assert!(log.contains("Reassign the sales records before deleting this employee."), "the exception's message is shown: {log}");
    assert!(log.contains("REASSIGN_SALES"), "{log}");
    assert_eq!(dt_select(&rig.session, &format!("SELECT V FROM {s}_T WHERE ID = 1")), "fine", "nothing was written");
    assert_eq!(rig.staged(), (1, 0), "the edit is still staged, to be corrected");
    // The staged edit is corrected and applied; an insert the trigger refuses with a message of its own.
    rig.edit_cell(0, 1, "better");
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(dt_select(&rig.session, &format!("SELECT V FROM {s}_T WHERE ID = 1")), "better");
    rig.stage_insert(r#"{"ID": 2, "V": "held"}"#);
    rig.apply();
    rig.wait_apply_finished_or_error();
    let log = rig.log_text().join("\n");
    assert!(log.contains("the trigger refuses 2"), "the message the trigger gave: {log}");
    assert_eq!(dt_select(&rig.session, &format!("SELECT COUNT(*) FROM {s}_T")), "1");
}
