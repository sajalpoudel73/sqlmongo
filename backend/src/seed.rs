//! Demo data: users, products, orders, order_items.

use anyhow::Result;
use bson::oid::ObjectId;
use bson::{doc, Bson, DateTime, Document};
use mongodb::Client;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }
}

const DAY: i64 = 86_400_000;
const Y2023: i64 = 1_672_531_200_000;
const Y2024: i64 = 1_704_067_200_000;

pub async fn seed(client: &Client, db_name: &str) -> Result<()> {
    let db = client.database(db_name);
    for c in ["users", "products", "orders", "order_items"] {
        db.collection::<Document>(c).drop().await?;
    }
    let mut r = Rng(42);
    let first = ["Ada", "Linus", "Grace", "Alan", "Margaret", "Dennis", "Barbara", "Ken", "Radia", "Tim", "Hedy", "Guido"];
    let last = ["Lovelace", "Torvalds", "Hopper", "Turing", "Hamilton", "Ritchie", "Liskov", "Thompson", "Perlman", "Berners", "Lamarr", "Rossum"];
    let countries = [("US", "Austin"), ("DE", "Berlin"), ("NP", "Kathmandu"), ("JP", "Tokyo"), ("BR", "Recife"), ("GB", "Leeds")];
    let tags = ["early-adopter", "newsletter", "vip", "beta", "partner"];

    let mut users = vec![];
    let mut user_ids = vec![];
    for i in 0..60 {
        let id = ObjectId::new();
        user_ids.push(id);
        let (country, city) = *r.pick(&countries);
        let name = format!("{} {}", r.pick(&first), r.pick(&last));
        let mut u = doc! {
            "_id": id,
            "name": name.clone(),
            "email": format!("user{i}@example.com"),
            "age": 18 + r.below(50) as i32,
            "country": country,
            "plan": *r.pick(&["free", "pro", "team"]),
            "active": r.below(10) > 1,
            "address": {"city": city, "zip": format!("{:05}", r.below(99999))},
            "tags": (0..r.below(3)).map(|_| Bson::String(r.pick(&tags).to_string())).collect::<Vec<_>>(),
            "created_at": DateTime::from_millis(Y2023 + (r.below(365) as i64) * DAY),
        };
        if r.below(3) == 0 {
            u.insert("phone", format!("+1-555-{:04}", r.below(10000)));
        }
        users.push(u);
    }
    db.collection::<Document>("users").insert_many(users).await?;

    let cats = ["books", "games", "gear", "toys"];
    let mut products = vec![];
    let mut product_ids = vec![];
    for i in 0..24 {
        let id = ObjectId::new();
        product_ids.push((id, 5.0 + (r.below(9500) as f64) / 100.0));
        products.push(doc! {
            "_id": id, "sku": format!("SKU-{:03}", i + 1), "name": format!("Product {}", i + 1),
            "category": cats[i % cats.len()], "price": product_ids[i].1, "stock": r.below(200) as i32,
        });
    }
    db.collection::<Document>("products").insert_many(products).await?;

    let statuses = ["paid", "paid", "paid", "shipped", "cancelled", "pending"];
    let mut orders = vec![];
    let mut items = vec![];
    // only the first 50 users order, so 10 users have no orders (handy for LEFT JOIN demos)
    for _ in 0..400 {
        let oid = ObjectId::new();
        let user = user_ids[r.below(50)];
        let mut total = 0.0;
        for _ in 0..(1 + r.below(4)) {
            let (pid, price) = product_ids[r.below(product_ids.len())];
            let qty = 1 + r.below(3) as i32;
            total += price * qty as f64;
            items.push(doc! {"order_id": oid, "product_id": pid, "qty": qty, "unit_price": price});
        }
        orders.push(doc! {
            "_id": oid, "user_id": user, "status": *r.pick(&statuses),
            "total": (total * 100.0).round() / 100.0,
            "created_at": DateTime::from_millis(Y2024 + (r.below(360) as i64) * DAY),
        });
    }
    db.collection::<Document>("orders").insert_many(orders).await?;
    db.collection::<Document>("order_items").insert_many(items).await?;
    Ok(())
}
