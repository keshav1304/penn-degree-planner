use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use axum::{
    debug_handler,
    extract::{Query, State},
    http::{header, Method},
    routing::{get, post},
    Json, Router,
};
use degree_planner::analytics::{self, ScheduleGenerateEvent};
use degree_planner::course::{self, search_courses, Course, CourseSearchHit};
use degree_planner::major::{
    all_concentrations, all_majors, concentrations_for_program, degree_catalog, minor_catalog,
    resolve_major,
};
use degree_planner::requirement::{self, MappedRequirement, PoolCoverageInfo};
use degree_planner::scheduler::{generate_schedule, ScheduleInput, ScheduleOutput};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tower::ServiceBuilder;
use tower_http::cors::{Any, CorsLayer};
use vercel_runtime::axum::VercelLayer;

const ANALYTICS_INSERT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
struct AppState {
    db: Option<PgPool>,
}

#[tokio::main]
async fn main() {
    // Local `.env` next to Cargo.toml (gitignored). Existing shell env wins.
    let manifest_env = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".env");
    if manifest_env.is_file() {
        let _ = dotenvy::from_path(&manifest_env);
    }
    let _ = dotenvy::dotenv();

    let db = match std::env::var("DATABASE_URL") {
        Ok(url) if !url.is_empty() => match analytics::connect(&url).await {
            Ok(pool) => {
                eprintln!("analytics: connected to Postgres");
                Some(pool)
            }
            Err(err) => {
                eprintln!("analytics: failed to connect ({err}); continuing without DB");
                None
            }
        },
        _ => {
            eprintln!("analytics: DATABASE_URL unset; schedule generates will not be recorded");
            None
        }
    };

    let state = AppState { db };

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::POST, Method::PUT, Method::DELETE])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION]);

    let app = Router::new()
        .route("/", get(root_get).post(root_post))
        .route("/all_courses", get(all_courses_get))
        .route("/search_courses", get(search_courses_get))
        .route("/course_cu_map", get(course_cu_map_get))
        .route("/course", get(course_get))
        .route("/all_majors", get(all_majors_get))
        .route("/degree_catalog", get(degree_catalog_get))
        .route("/minor_catalog", get(minor_catalog_get))
        .route("/concentrations", get(concentrations_get))
        .route("/all_concentrations", get(all_concentrations_get))
        .route("/generate_schedule", post(generate_schedule_post))
        .layer(cors)
        .with_state(state);

    // Vercel sets VERCEL at runtime and owns the listener. Local `cargo run`
    // and Fly leave it unset and keep the long-running server on PORT.
    if std::env::var("VERCEL").is_ok() {
        let service = ServiceBuilder::new().layer(VercelLayer::new()).service(app);
        if let Err(err) = vercel_runtime::run(service).await {
            eprintln!("vercel runtime error: {err}");
            std::process::exit(1);
        }
    } else {
        let port = std::env::var("PORT").unwrap_or_else(|_| "8080".to_string());
        let address = format!("0.0.0.0:{port}");
        let listener = tokio::net::TcpListener::bind(&address).await.unwrap();
        axum::serve(listener, app).await.unwrap();
    }
}

#[derive(Serialize)]
struct SimpleResponse {
    response_str: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct RootPostInput {
    taken: Vec<String>,
    major: String,
    school: String,
    concentration: Option<String>,
}

#[derive(Serialize)]
struct RootPostOutput {
    fulfilled_requirements: Vec<MappedRequirement>,
    unfulfilled_requirements: Vec<MappedRequirement>,
    suggested_for_unfulfilled: Vec<MappedRequirement>,
    unapplicable_courses: Vec<String>,
    pool_coverage_info: Vec<PoolCoverageInfo>,
    error: Option<String>,
}

#[debug_handler]
async fn root_get() -> Json<SimpleResponse> {
    Json(SimpleResponse {
        response_str: "GET does not exist for /".to_string(),
    })
}

#[debug_handler]
async fn root_post(Json(payload): Json<RootPostInput>) -> Json<RootPostOutput> {
    let taken = payload.taken;
    let major = payload.major;
    let school = payload.school;
    let concentrations: Vec<String> = payload.concentration.clone().into_iter().collect();

    if let Some(major_req_unwrapped) = resolve_major(&school, &major, &concentrations) {
        let cu_map = degree_planner::penn_data::courses_data::cu_map();
        let validation = requirement::validate_courses_for_degree(
            major_req_unwrapped.requirements.clone(),
            &taken,
            cu_map,
        );
        let mut fulfilled_requirements = validation.fulfilled;
        let unfulfilled_requirements = validation.unfulfilled;
        let pool_coverage_info = validation.pool_coverage_info;

        fulfilled_requirements.sort_by_key(|r| r.requirement.get_category());
        let suggested_for_unfulfilled = requirement::suggest_courses_for_requirements(
            &unfulfilled_requirements,
            &taken,
            cu_map,
            None,
            None,
        );

        let mut unapplicable_courses = taken.clone();
        for req in &fulfilled_requirements {
            for course_id in &req.course_ids {
                if unapplicable_courses.contains(course_id) {
                    unapplicable_courses.retain(|x| x != course_id);
                }
            }
        }
        Json(RootPostOutput {
            fulfilled_requirements,
            unfulfilled_requirements,
            suggested_for_unfulfilled,
            unapplicable_courses,
            pool_coverage_info,
            error: None,
        })
    } else {
        Json(RootPostOutput {
            fulfilled_requirements: vec![],
            unfulfilled_requirements: vec![],
            suggested_for_unfulfilled: vec![],
            unapplicable_courses: vec![],
            pool_coverage_info: vec![],
            error: Some(
                "Major provided is not valid or has no data associated with it yet!".to_string(),
            ),
        })
    }
}

#[debug_handler]
async fn all_majors_get() -> Json<BTreeMap<String, Vec<String>>> {
    Json(all_majors())
}

#[debug_handler]
async fn degree_catalog_get() -> Json<Vec<degree_planner::major::SchoolCatalogEntry>> {
    Json(degree_catalog())
}

#[debug_handler]
async fn minor_catalog_get() -> Json<Vec<degree_planner::major::SchoolCatalogEntry>> {
    Json(minor_catalog())
}

#[derive(Debug, Deserialize)]
struct ConcentrationsGetParams {
    school: String,
    major: String,
    /// `"major"` (default) or `"minor"`.
    kind: Option<String>,
}

#[derive(Serialize)]
struct ConcentrationsResponse {
    concentrations: Vec<String>,
}

#[debug_handler]
async fn concentrations_get(
    Query(params): Query<ConcentrationsGetParams>,
) -> Json<ConcentrationsResponse> {
    let kind = params.kind.as_deref().unwrap_or("major");
    Json(ConcentrationsResponse {
        concentrations: concentrations_for_program(&params.school, &params.major, kind),
    })
}

#[debug_handler]
async fn all_concentrations_get() -> Json<BTreeMap<String, Vec<String>>> {
    Json(all_concentrations())
}

#[debug_handler]
async fn all_courses_get() -> Json<&'static [Course]> {
    Json(degree_planner::penn_data::courses_data::courses())
}

#[derive(Debug, Deserialize)]
struct SearchCoursesParams {
    q: String,
    limit: Option<usize>,
}

#[derive(Serialize)]
struct SearchCoursesResponse {
    courses: Vec<CourseSearchHit>,
}

#[debug_handler]
async fn search_courses_get(
    Query(params): Query<SearchCoursesParams>,
) -> Json<SearchCoursesResponse> {
    Json(SearchCoursesResponse {
        courses: search_courses(&params.q, params.limit),
    })
}

#[debug_handler]
async fn course_cu_map_get() -> Json<&'static HashMap<String, f64>> {
    Json(degree_planner::penn_data::courses_data::cu_map())
}

#[derive(Debug, Deserialize)]
struct CourseGetParams {
    course_id: String,
}

#[debug_handler]
async fn course_get(Query(params): Query<CourseGetParams>) -> Json<Course> {
    let empty = || Course {
        dept_code: String::new(),
        course_code: String::new(),
        title: String::new(),
        description: None,
        semester: None,
        prereq: None,
        cu: 0.0,
        also_offered_as: None,
        mutually_exclusive: None,
        coreq: None,
    };

    match course::find_course("all_courses.csv", &params.course_id) {
        Ok(Some(val)) => Json(val),
        Ok(None) | Err(_) => Json(empty()),
    }
}

#[debug_handler]
async fn generate_schedule_post(
    State(state): State<AppState>,
    Json(payload): Json<ScheduleInput>,
) -> Json<ScheduleOutput> {
    let started = Instant::now();
    let payload_for_event = payload.clone();
    let output = tokio::task::spawn_blocking(move || generate_schedule(payload))
        .await
        .expect("generate_schedule worker");
    let latency_ms = started.elapsed().as_millis().min(i32::MAX as u128) as i32;

    if let Some(pool) = state.db.clone() {
        let event =
            ScheduleGenerateEvent::from_request_and_output(&payload_for_event, &output, latency_ms);
        // Awaited, not spawned: a Fluid instance can pause once this response
        // is in flight no longer, which would drop a background insert.
        match tokio::time::timeout(
            ANALYTICS_INSERT_TIMEOUT,
            analytics::insert_schedule_generate(&pool, &event),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => eprintln!("analytics: insert failed: {err}"),
            Err(_) => eprintln!("analytics: insert timed out"),
        }
    }

    Json(output)
}
