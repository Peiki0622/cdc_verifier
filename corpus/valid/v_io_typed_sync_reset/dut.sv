module v_io_typed_sync_reset (
    input  logic       clk,
    input  logic       srst,
    input  logic [3:0] d_in,
    output logic       tog_q,
    output logic [3:0] data_q
);
    always_ff @(posedge clk) begin
        if (srst) tog_q <= 1'b0;
        else      tog_q <= ~tog_q;
    end

    always_ff @(posedge clk) begin
        if (srst) data_q <= 4'h0;
        else      data_q <= d_in;
    end
endmodule
