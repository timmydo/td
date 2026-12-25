use super::*;

#[test]
fn a_querys_answer_does_not_depend_on_how_many_elements_there_are() {
    let mut p = page(
        &format!(
            "<ul>{}</ul>{}<b class=x>last</b>",
            "<li></li>".repeat(2000),
            "<br>".repeat(45_000)
        ),
        false,
    );
    run(
        &mut p,
        r#"
        const count=s=>document.querySelectorAll(s).length;
        if(count("li:first-child")!==1 || count("li:nth-child(odd)")!==1000) throw 1;
        if(count("li:nth-last-of-type(2n)")!==1000) throw 2;
        if(count("input,button,textarea,select")!==0) throw 3;
        if(document.querySelector(".x").textContent!=="last") throw 4;
    "#,
    );
}
