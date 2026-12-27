pub mod conversions;
pub mod telemetry;
pub mod vector_xlite_grpc;

pub mod proto {
    tonic::include_proto!("vectorxlite_pb");
}
