//! Shared infrastructure for Vela Core end-to-end tests.

mod adapters;
mod harness;
mod reporting;

#[cfg(doctest)]
#[doc = include_str!("../../doc/e2e/modules/case-dsl.md")]
mod case_dsl_examples {}

pub use adapters::{
    ClientError, ClientReply, ConnectionEnd, EventCursor, EventFilter, EventKind, EventMatch,
    EventWait, MessageMatcher, ModelCall, ModelExchange, ModelMatch, ModelMock, ModelMockError,
    ModelResponse, ModelStreamEnd, ModelVerification, ObservedEvent, RequestInfo, RequestMatcher,
    RequestOperation, RunOutput, TestClient, ToolCallScript,
};
pub use harness::{
    CaseDefinitionError, CaseExecutionError, CasePhase, CaseRunError, CaseRunner, ExpectedTurn,
    RunObservation, ScenarioContext, ScenarioError, ScenarioFn, ScenarioFuture, SuiteCaseResult,
    SuiteDefaults, SuiteResult, Tag, TestCase, TestConfig, TestConfigOverride, TestSuite, run_case,
    run_suite, validate_catalog,
};
pub use reporting::{
    AssertionSummary, BATCH_DIR_ENV, BATCH_ID_ENV, BATCH_TEMP_ENV, BatchEndReason, BatchEvent,
    BatchEventData, BatchEventKind, BatchFinished, BatchMetadata, BatchReplay, BatchReporter,
    BatchSummary, CaseConfigSummary, CaseOutcome, CaseReporter, CaseSnapshot, CaseStatus,
    ConcurrentWave, CoreEventDetail, CoreEventSummary, CoreMemorySample, Diagnostic,
    FieldDifference, LatencyPercentiles, MessageTiming, ReadError, ReportError, ReportReader,
    StreamOutput, TerminalReportOptions, WriteReceipt, latency_percentiles, render_batch_list,
    render_batch_report,
};
