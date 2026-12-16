use super::*;

#[test]
fn location_uses_the_final_address_and_never_navigates() {
    let start = "https://initial.example/go";
    let final_url = "https://example.org/posts/new?q=1";
    let markup = r#"<base href="../links/"><p id=x>before</p>
        <script>
          if(document.URL===location.href && document.documentURI===String(location) &&
             location===document.location && location.href==="https://example.org/posts/new?q=1" &&
             location.hash==="" && document.referrer==="" &&
             document.baseURI==="https://example.org/links/" &&
             !Reflect.set(window,"location","/other") && !Reflect.set(location,"href","/other"))
            document.getElementById('x').textContent='ok';
        </script>"#;
    let table = Arc::new(Table::default().redirect(start, final_url).page(
        final_url,
        "text/html",
        markup,
    ));
    let mut app = app_over(table.clone());
    app.script = true;
    app.open("https://initial.example/go#private");
    settle(&mut app);
    relaid(&mut app);
    assert_eq!(page_text(&app).trim(), "ok");
    assert_eq!(table.urls(), [start, final_url]);
}
