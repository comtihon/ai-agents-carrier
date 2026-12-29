use carrier_store::Store;

use super::*;
use crate::testing::user;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Tea {
    cups: u32,
    kind: Option<String>,
}

impl SettingsSection for Tea {
    const NAME: &'static str = "tea";

    fn check(&self) -> Result<()> {
        if self.cups > 9 {
            return Err(Error::Invalid("nobody drinks that much".into()));
        }
        Ok(())
    }
}

struct NoCoffee;

#[async_trait]
impl SectionCheck for NoCoffee {
    async fn check(&self, _: &Caller, value: &Value) -> Result<()> {
        if value["kind"] == "coffee" {
            return Err(Error::Invalid("that is not tea".into()));
        }
        Ok(())
    }
}

fn desk() -> (SettingsDesk, AdminSettings) {
    let store = Store::memory();
    let desk = SettingsDesk::new(store.repository(), [SectionEntry::of::<Tea>().checked(Arc::new(NoCoffee))]);
    (desk.unwrap(), AdminSettings::new(store.repository()))
}

fn fields(value: Value) -> Object {
    value.as_object().cloned().unwrap()
}

#[tokio::test]
async fn a_field_that_is_left_out_stays_and_null_is_the_default() {
    let (desk, settings) = desk();
    assert_eq!(settings.get::<Tea>().await.unwrap(), Tea::default());
    let saved = desk.save(&Caller::System, "tea", &fields(json!({"cups": 3, "kind": "green"})), Some(0)).await.unwrap();
    assert_eq!((saved.version, saved.value), (1, json!({"cups": 3, "kind": "green"})));
    desk.save(&Caller::System, "tea", &fields(json!({"cups": 4})), None).await.unwrap();
    assert_eq!(settings.get::<Tea>().await.unwrap(), Tea { cups: 4, kind: Some("green".into()) });
    let saved = desk.save(&Caller::System, "tea", &fields(json!({"cups": null})), Some(2)).await.unwrap();
    assert_eq!((saved.value, saved.defaults), (json!({"cups": 0, "kind": "green"}), json!({"cups": 0, "kind": null})));
}

#[tokio::test]
async fn what_makes_no_sense_is_not_stored() {
    let (desk, settings) = desk();
    for wrong in [json!({"cups": 10}), json!({"cups": "many"}), json!({"cupz": 1}), json!({"kind": "coffee"})] {
        let error = desk.save(&Caller::System, "tea", &fields(wrong), None).await.unwrap_err();
        assert!(matches!(error, Error::Invalid(_)), "{error:?}");
    }
    assert_eq!(settings.get::<Tea>().await.unwrap(), Tea::default());
    desk.save(&Caller::System, "tea", &fields(json!({"cups": 1})), None).await.unwrap();
    let outdated = desk.save(&Caller::System, "tea", &fields(json!({"cups": 2})), Some(0)).await.unwrap_err();
    assert!(matches!(outdated, Error::Conflict(_)));
    assert!(matches!(desk.get(&Caller::System, "coffee").await.unwrap_err(), Error::NotFound(_)));
}

#[tokio::test]
async fn only_super_admins_get_in() {
    let (desk, _) = desk();
    let ann = user("ann");
    assert!(matches!(desk.list(&ann).await.unwrap_err(), Error::Forbidden(_)));
    assert!(matches!(desk.get(&ann, "tea").await.unwrap_err(), Error::Forbidden(_)));
    assert!(matches!(desk.save(&ann, "tea", &Object::new(), None).await.unwrap_err(), Error::Forbidden(_)));
    assert_eq!(desk.list(&Caller::System).await.unwrap().len(), 1);
}

#[test]
fn two_sections_cannot_share_a_name() {
    let store = Store::memory();
    assert!(SettingsDesk::new(store.repository(), [SectionEntry::of::<Tea>(), SectionEntry::of::<Tea>()]).is_err());
}
