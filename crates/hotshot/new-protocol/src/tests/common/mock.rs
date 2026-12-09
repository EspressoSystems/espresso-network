use hotshot_example_types::{node_types::TestTypes, storage_types::TestStorage};

use crate::{coordinator::Coordinator, storage::Storage};

pub type MockCoordinator<T = TestTypes> = Coordinator<T, Storage<T, TestStorage<T>>>;
