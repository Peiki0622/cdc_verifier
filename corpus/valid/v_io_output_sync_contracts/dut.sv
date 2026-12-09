module v_io_output_sync_contracts (
    input  logic       clk_a,
    input  logic       clk_b,
    input  logic       d_a,
    input  logic [3:0] bus_a,
    input  logic       d_b,
    output logic       q_a,
    output logic [3:0] q_bus,
    output logic       q_b,
    output logic       clk_fwd,
    output logic       tie_o,
    output logic       thru_o
);
    always_ff @(posedge clk_a) begin
        q_a   <= d_a;
        q_bus <= bus_a;
    end

    always_ff @(posedge clk_b) begin
        q_b <= d_b;
    end

    assign clk_fwd = clk_a;
    assign tie_o   = 1'b0;
    assign thru_o  = d_a;
endmodule
