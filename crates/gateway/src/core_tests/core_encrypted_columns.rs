#[laravel::test(app = crate::app::testing)]
async fn rotation_covers_every_encrypted_column_in_the_schema() {
    crate::db::secrets::assert_encrypted_columns_registered().await;
}
