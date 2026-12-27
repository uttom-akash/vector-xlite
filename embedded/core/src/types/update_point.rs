/// Replaces the vector and/or the payload of an existing record.
///
/// At least one of `vector` and `payload_insert_query` must be set:
/// - `vector` replaces the vector in the HNSW index. It must have the
///   dimension of the collection.
/// - `payload_insert_query` replaces the whole payload row. It is an INSERT
///   statement in the same form as [`crate::types::InsertPoint`]'s; the row
///   with this id is deleted and the statement is run with the id as rowid.
///
/// The update is atomic: if any step fails, the old vector and payload stay.
/// Updating an id that does not exist fails with
/// [`crate::error::VecXError::NotFound`] and changes nothing (it is not an upsert).
///
/// # Examples
///
/// ```
/// use vector_xlite::types::UpdatePoint;
///
/// let update_point = UpdatePoint::builder()
///     .collection_name("products")
///     .id(42)
///     .vector(vec![0.1, 0.2, 0.3])
///     .build()
///     .expect("Failed to build update point");
/// ```
#[derive(Debug, Clone)]
pub struct UpdatePoint {
    pub collection_name: String,
    pub id: u64,
    pub vector: Option<Vec<f32>>,
    pub payload_insert_query: Option<String>,
}

impl UpdatePoint {
    /// Creates a new builder for constructing an UpdatePoint.
    pub fn builder() -> UpdatePointBuilder {
        UpdatePointBuilder::default()
    }
}

/// Builder for constructing UpdatePoint instances with validation.
#[derive(Debug, Default)]
pub struct UpdatePointBuilder {
    collection_name: Option<String>,
    id: Option<u64>,
    vector: Option<Vec<f32>>,
    payload_insert_query: Option<String>,
}

impl UpdatePointBuilder {
    /// Sets the collection that holds the record.
    pub fn collection_name<S: Into<String>>(mut self, name: S) -> Self {
        self.collection_name = Some(name.into());
        self
    }

    /// Sets the id of the record to update.
    pub fn id(mut self, id: u64) -> Self {
        self.id = Some(id);
        self
    }

    /// Sets the new vector.
    pub fn vector(mut self, vector: Vec<f32>) -> Self {
        self.vector = Some(vector);
        self
    }

    /// Sets the INSERT statement that creates the new payload row.
    pub fn payload_insert_query<S: Into<String>>(mut self, query: S) -> Self {
        self.payload_insert_query = Some(query.into());
        self
    }

    /// Builds the UpdatePoint.
    ///
    /// # Errors
    ///
    /// Returns an error if `collection_name` or `id` is missing, if the vector
    /// is empty, or if neither a vector nor a payload query is given.
    pub fn build(self) -> Result<UpdatePoint, String> {
        let collection_name = self
            .collection_name
            .ok_or_else(|| "Collection name must be provided.".to_string())?;

        let id = self.id.ok_or_else(|| "ID must be provided.".to_string())?;

        if matches!(&self.vector, Some(v) if v.is_empty()) {
            return Err("Vector must not be empty.".to_string());
        }

        if self.vector.is_none() && self.payload_insert_query.is_none() {
            return Err("Vector or payload insert query must be provided.".to_string());
        }

        Ok(UpdatePoint {
            collection_name,
            id,
            vector: self.vector,
            payload_insert_query: self.payload_insert_query,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_with_vector_only() {
        let point = UpdatePoint::builder()
            .collection_name("c")
            .id(7)
            .vector(vec![1.0, 2.0])
            .build()
            .unwrap();
        assert_eq!(point.collection_name, "c");
        assert_eq!(point.id, 7);
        assert_eq!(point.vector, Some(vec![1.0, 2.0]));
        assert!(point.payload_insert_query.is_none());
    }

    #[test]
    fn builds_with_payload_only() {
        let point = UpdatePoint::builder()
            .collection_name("c")
            .id(7)
            .payload_insert_query("insert into c(rowid, name) values (?1, 'a')")
            .build()
            .unwrap();
        assert!(point.vector.is_none());
        assert!(point.payload_insert_query.is_some());
    }

    #[test]
    fn rejects_missing_collection_name() {
        let err = UpdatePoint::builder().id(1).vector(vec![1.0]).build().unwrap_err();
        assert_eq!(err, "Collection name must be provided.");
    }

    #[test]
    fn rejects_missing_id() {
        let err = UpdatePoint::builder()
            .collection_name("c")
            .vector(vec![1.0])
            .build()
            .unwrap_err();
        assert_eq!(err, "ID must be provided.");
    }

    #[test]
    fn rejects_nothing_to_update() {
        let err = UpdatePoint::builder().collection_name("c").id(1).build().unwrap_err();
        assert_eq!(err, "Vector or payload insert query must be provided.");
    }

    #[test]
    fn rejects_empty_vector() {
        let err = UpdatePoint::builder()
            .collection_name("c")
            .id(1)
            .vector(vec![])
            .build()
            .unwrap_err();
        assert_eq!(err, "Vector must not be empty.");
    }
}
